use meka_base::permission::SharedPermission;
use meka_provider::mock::{MockEvent, MockProvider, MockStopReason, text_round};
use meka_tools::session::CompactRequest;

use super::*;
use crate::{
    testing::{agent_for_test, agent_with_registry_for_test},
    tests::{
        alternating_turns, assistant_message, assistant_tool_use, tool_result_message, user_message,
    },
};

/// A compaction's message as the boundary records it.
fn summary_message(text: String) -> Message {
    Message {
        role: Role::User,
        content: vec![ContentBlock::Summary { text }],
        provider_fields: None,
    }
}

/// The attempt cap binds, and the counter that enforces it counts up: the cancellation test
/// never reaches `retries += 1`, and a counter stuck at zero would retry until
/// [`meka_provider::retry::RETRY_BUDGET`] runs out, with up to a completion billed per
/// attempt.
///
/// Four rounds against a cap of three attempts: the fourth would succeed, so a run that reaches
/// it is exactly the runaway being guarded against, and `completions()` says which happened.
/// Virtual time keeps the backoff free, and `should_retry_provider_error` measures its budget
/// on tokio's clock, which moves only by the backoff's own few seconds of waiting, far inside
/// the budget, so the budget cannot fire first and steal the assertion.
#[tokio::test(start_paused = true)]
async fn compaction_stops_retrying_at_the_attempt_cap() {
    use meka_provider::mock::{MockEvent, MockProvider, MockStopReason};

    let failure = || {
        vec![MockEvent::FailRetryable {
            message: "529 overloaded".to_string(),
            retry_after_secs: None,
        }]
    };
    let mock = Arc::new(MockProvider::from_rounds(vec![
        failure(),
        failure(),
        failure(),
        vec![
            MockEvent::Text {
                text: "a summary the cap should never let us reach".to_string(),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::EndTurn,
            },
        ],
    ]));
    let provider: Arc<dyn Provider> = mock.clone();
    let (agent, _store) = agent_for_test(provider).await;

    let error = agent
        .complete_with_retry(
            "a test call",
            CompletionRequest::new("system", &[], &[]),
            None,
            &CancellationToken::new(),
            &CancellationToken::new(),
        )
        .await
        .expect_err("three failures spend the cap, so the fourth round is never asked for");
    assert!(
        matches!(error, MekaError::RetryableProvider { .. }),
        "the provider's own last failure is what the caller has to see: {error}"
    );
    assert_eq!(
        mock.completions().len(),
        usize::try_from(meka_provider::retry::MAX_PROVIDER_RETRIES).unwrap_or(usize::MAX) + 1,
        "one initial attempt plus MAX_PROVIDER_RETRIES, and not one more"
    );
}

/// The wait between compaction's retries races the caller's token: a bare `tokio::time::sleep`
/// inside the round would sit out a `Retry-After` of up to
/// [`meka_provider::retry::RETRY_AFTER_CAP`] once per attempt, once per iteration, making
/// compaction the one provider call the user cannot stop.
///
/// The hint is five seconds and the cancel lands a tenth of a second in, so a neutered
/// `select!` takes the full five and then answers `Ok` from the second round, failing both
/// assertions rather than hanging.
///
/// Canceled during the wait rather than before the call: `compact_session` reaches this helper
/// with an already-canceled token on its ordinary interrupt path, and that call is meant to go
/// through.
#[tokio::test]
async fn a_retry_wait_ends_when_the_turn_is_canceled() {
    use meka_provider::mock::{MockEvent, MockProvider, MockStopReason};

    let provider: Arc<dyn Provider> = Arc::new(MockProvider::from_rounds(vec![
        vec![MockEvent::FailRetryable {
            message: "overloaded".to_string(),
            retry_after_secs: Some(5),
        }],
        vec![
            MockEvent::Text {
                text: "a summary nobody asked for any more".to_string(),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::EndTurn,
            },
        ],
    ]));

    let cancellation = CancellationToken::new();
    tokio::spawn({
        let cancellation = cancellation.clone();
        async move {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            cancellation.cancel();
        }
    });
    let (agent, _store) = agent_for_test(provider).await;
    let started = std::time::Instant::now();
    let error = agent
        .complete_with_retry(
            "a test call",
            CompletionRequest::new("system", &[], &[]),
            None,
            &cancellation,
            &cancellation,
        )
        .await
        .expect_err("a canceled turn does not wait out the provider's hint");

    assert!(
        matches!(error, MekaError::Interrupted),
        "the user stopped it, so that is what the caller has to hear rather than the \
             provider's complaint: {error}"
    );
    assert!(
        started.elapsed() < std::time::Duration::from_secs(1),
        "the wait has to end on the token, not run to the hint: {:?}",
        started.elapsed()
    );
}

/// A conversation too short to be worth a boundary is summarized whole, except for the
/// request the model is about to answer: `compact_session` forces `keep_recent` for a trailing
/// prompt, and the split has to honor that below `MIN_SUMMARIZE` too, or the model answers a
/// paraphrase of the user's words.
#[test]
fn compaction_split_small_summarizes_all_but_a_trailing_prompt() {
    let messages = vec![user_message("a"), assistant_message("b"), user_message("c")];
    let (head, tail) = compute_compaction_split(&messages, 10_000);
    assert_eq!(head.len(), 2);
    assert_eq!(tail.len(), 1);
    assert_eq!(tail[0].text_content(), "c");

    // Answered, so nothing is owed verbatim.
    let messages = vec![
        user_message("a"),
        assistant_message("b"),
        user_message("c"),
        assistant_message("d"),
    ];
    let (head, tail) = compute_compaction_split(&messages, 10_000);
    assert_eq!(head.len(), 4);
    assert!(tail.is_empty());

    // A trailing tool result belongs to the call before it; alone it would be an orphan.
    let messages = vec![
        user_message("a"),
        assistant_tool_use(),
        tool_result_message(),
    ];
    let (head, tail) = compute_compaction_split(&messages, 10_000);
    assert_eq!(head.len(), 3);
    assert!(tail.is_empty());
}

#[test]
fn compaction_split_keeps_recent_tail_within_budget() {
    let mut messages = Vec::new();
    for i in 0..6 {
        messages.push(user_message(&format!("user {i}")));
        messages.push(assistant_message(&format!("assistant {i}")));
    }
    let (head, tail) = compute_compaction_split(&messages, 30);
    // The split partitions the whole conversation.
    assert_eq!(head.len() + tail.len(), messages.len());
    // A small budget keeps only a recent slice, leaving a real head to summarize.
    assert!(head.len() >= 4);
    assert!(!tail.is_empty() && tail.len() < messages.len());
    // The kept window starts on a clean user boundary.
    assert!(
        tail[0].opens_turn(),
        "the tail opens on a turn, never on a result envelope"
    );
}

#[test]
fn compaction_split_does_not_orphan_tool_results() {
    let messages = vec![
        user_message("first"),
        assistant_message("r1"),
        user_message("second"),
        assistant_message("r2"),
        user_message("third"),
        assistant_tool_use(),
        tool_result_message(),
        assistant_message("final"),
    ];
    // A budget that naively cuts inside the assistant(tool_use)->user(tool_result) chain must
    // snap back to the call that opens it, so the pair stays together in the tail.
    let (head, tail) = compute_compaction_split(&messages, 20);
    assert_eq!(head.len() + tail.len(), messages.len());
    assert!(opens_a_boundary(&tail[0]), "{:?}", tail[0]);
    assert!(
        tail[0].role == Role::Assistant || tail[0].opens_turn(),
        "the tail opens on a call or on a turn, never on a result envelope"
    );
    if tail[0].role == Role::Assistant {
        assert!(
            tail[1].role == Role::User && !tail[1].opens_turn(),
            "a tail opened by a call carries the call's result next"
        );
    }
}

/// A compaction inside a turn keeps that turn's latest rounds and summarizes the earlier ones
/// with the history. A boundary only at plain user messages has two outcomes here, neither of
/// them this: the whole turn kept, or none of it.
#[test]
fn a_compaction_inside_a_turn_keeps_its_latest_rounds() {
    let mut messages = vec![
        user_message("earlier question"),
        assistant_message("earlier answer"),
        user_message("another question"),
        assistant_message("another answer"),
        user_message("the task this turn is on"),
    ];
    for _ in 0..6 {
        messages.push(assistant_tool_use());
        messages.push(tool_result_message());
    }
    // Room for the last two rounds and not a third.
    let budget: u64 = messages[messages.len() - 4..]
        .iter()
        .map(meka_base::tokens::estimate_message)
        .sum();
    let (head, tail) = compute_compaction_split(&messages, budget);
    assert_eq!(tail.len(), 4, "two rounds, each a call and its result");
    assert_eq!(tail[0].role, Role::Assistant);
    assert!(tail[1].role == Role::User && !tail[1].opens_turn());
    assert_eq!(head.len(), messages.len() - 4);
    assert!(
        head.iter()
            .any(|message| message.text_content() == "the task this turn is on"),
        "the turn's prompt and earlier rounds go into the summary"
    );
}

// Compaction strategy selection and the fallback.
//
// The fallback exists because `Provider::complete` carries no `tool_choice` on any backend, so
// `context_replace` cannot be forced. Both outcomes are reachable in production and so are
// asserted here.
fn replace_round(summary: &str, keep_recent: Option<bool>) -> Vec<MockEvent> {
    let mut input = serde_json::json!({ "summary": summary });
    if let Some(keep_recent) = keep_recent {
        input["keep_recent"] = serde_json::json!(keep_recent);
    }
    vec![
        MockEvent::ToolUseStart {
            id: "call-1".to_string(),
            name: "context_replace".to_string(),
        },
        MockEvent::ToolUseEnd { input },
        MockEvent::MessageEnd {
            stop_reason: MockStopReason::ToolUse,
        },
    ]
}

/// Ten alternating turns, each large enough that the whole conversation overruns the tail
/// budget.
///
/// Size is load-bearing, not incidental: `compute_compaction_split` grows the tail until the
/// budget stops it, so a conversation that fits entirely inside the budget is summarized whole
/// with *no* tail at all. A small fixture would make every `keep_recent` assertion below pass
/// for the wrong reason.
fn conversation() -> Conversation {
    let body = "x".repeat(4_000);
    let mut conversation = Conversation::new();
    for index in 0..5 {
        conversation.append(Message::user(format!("user {index} {body}")));
        conversation.append(Message {
            role: Role::Assistant,
            content: vec![ContentBlock::Text {
                text: format!("assistant {index} {body}"),
                provider_fields: None,
            }],
            provider_fields: None,
        });
    }
    conversation
}

/// A tool that exists only to be found by name, so a checkpoint call resolves and reaches
/// the dispatch path under test. It records what each call was told: the session it
/// serves and the arguments that reached it.
type SeenCall = (Option<Uuid>, serde_json::Value);

struct StubTool {
    name: String,
    calls: Arc<std::sync::Mutex<Vec<SeenCall>>>,
}

#[async_trait::async_trait]
impl meka_tools::Tool for StubTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: self.name.clone(),
            description: "stub".to_string(),
            parameters: serde_json::json!({"type": "object", "properties": {}}),
            title: None,
            annotations: None,
            meta: None,
        }
    }

    fn required_permission(&self) -> meka_base::permission::Permission {
        meka_base::permission::Permission::Read
    }

    async fn execute(
        &self,
        input: serde_json::Value,
        context: meka_tools::ToolContext,
    ) -> Result<meka_tools::ToolOutput> {
        self.calls
            .lock()
            .expect("calls")
            .push((context.session_id, input));
        Ok(meka_tools::ToolOutput::text("stub ran".to_string(), false))
    }
}

/// A checkpoint tool is told which session it serves and receives its arguments through the
/// same admission as an inline call: an MCP tool called from a checkpoint carries
/// `meka/sessionId`, and a `background: true` does not reach a tool that never advertised the
/// key, nor detaches one that could run in the background.
#[tokio::test]
async fn a_checkpoint_tool_is_told_its_session_and_gets_admitted_arguments() {
    let provider = Arc::new(MockProvider::from_rounds(vec![
        vec![
            MockEvent::ToolUseStart {
                id: "call-1".to_string(),
                name: "memory_write".to_string(),
            },
            MockEvent::ToolUseEnd {
                input: serde_json::json!({"name": "note", "background": true}),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::ToolUse,
            },
        ],
        replace_round("summary", None),
    ]));
    let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
    let registry = meka_tools::ToolRegistry::for_test(vec![Arc::new(
        meka_tools::DetachableForTest(Arc::new(StubTool {
            name: "memory_write".to_string(),
            calls: calls.clone(),
        })),
    )]);
    let (agent, store) = agent_with_registry_and_checkpoint(provider, registry).await;
    let mut messages = conversation();
    agent.cells().session_id.set(
        store
            .create_session(None, "test-profile".to_string())
            .await
            .expect("create session"),
    );

    agent
        .compact_session(
            &mut messages,
            CompactRequest::new(CompactionTrigger::Manual),
            CancellationToken::new(),
        )
        .await
        .expect("compaction");

    let session_id = agent.session_id();
    let calls = calls.lock().expect("calls");
    assert_eq!(calls.len(), 1, "the checkpoint dispatched the stub once");
    assert_eq!(
        calls[0].0, session_id,
        "the tool is told the session it serves"
    );
    assert_eq!(
        calls[0].1,
        serde_json::json!({"name": "note"}),
        "Meka's own parameter is taken out at the checkpoint door too"
    );
}

/// A tool the checkpoint calls is the session's from the checkpoint's next round on, as a
/// turn's call is from its next request: each round names the tools as they stand.
#[tokio::test]
async fn a_checkpoint_round_names_the_tools_its_earlier_rounds_called() {
    let provider = Arc::new(MockProvider::from_rounds(vec![
        vec![
            MockEvent::ToolUseStart {
                id: "call-1".to_string(),
                name: "memory_write".to_string(),
            },
            MockEvent::ToolUseEnd {
                input: serde_json::json!({"name": "note"}),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::ToolUse,
            },
        ],
        replace_round("summary", None),
    ]));
    let registry = meka_tools::ToolRegistry::for_test(vec![Arc::new(StubTool {
        name: "memory_write".to_string(),
        calls: Arc::new(std::sync::Mutex::new(Vec::new())),
    })]);
    let (agent, store) = agent_with_registry_and_checkpoint(provider.clone(), registry).await;
    let mut messages = conversation();
    agent.cells().session_id.set(
        store
            .create_session(None, "test-profile".to_string())
            .await
            .expect("create session"),
    );
    agent
        .compact_session(
            &mut messages,
            CompactRequest::new(CompactionTrigger::Manual),
            CancellationToken::new(),
        )
        .await
        .expect("compaction");
    let written = meka_base::stats::ToolUsed {
        name: "memory_write".to_string(),
        mcp: false,
    };
    assert_eq!(provider.completion_tools_used(), vec![Vec::new(), vec![
        written
    ]]);
}

/// A compaction records the rounds its checkpoint ran, without what a provider needs back to
/// carry reasoning on, so a screen can show them under the compaction's row, and the summary
/// as written; the boundary records what the announcement carried, so a resumed session shows
/// what the live one did.
#[tokio::test]
async fn a_compaction_records_its_checkpoint_and_its_summary_as_announced() {
    let provider = Arc::new(MockProvider::from_rounds(vec![
        vec![
            MockEvent::ThinkingDelta {
                text: "saving the note first".to_string(),
            },
            MockEvent::ThinkingComplete {
                opaque: Some(meka_base::conversation::OpaqueReasoning::Signed {
                    signature: "sealed".to_string(),
                }),
            },
            MockEvent::ToolUseStart {
                id: "call-1".to_string(),
                name: "memory_write".to_string(),
            },
            MockEvent::ToolUseEnd {
                input: serde_json::json!({"name": "note"}),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::ToolUse,
            },
        ],
        replace_round("what I was doing", None),
    ]));
    let registry = meka_tools::ToolRegistry::for_test(vec![Arc::new(StubTool {
        name: "memory_write".to_string(),
        calls: Arc::new(std::sync::Mutex::new(Vec::new())),
    })]);
    let (mut agent, store) = agent_with_registry_and_checkpoint(provider, registry).await;
    let recorder = Arc::new(meka_base::ports::testing::Recorder::new());
    agent.cells.record_for_test(&recorder);
    let mut messages = conversation();
    agent.cells().session_id.set(
        store
            .create_session(None, "test-profile".to_string())
            .await
            .expect("create session"),
    );

    agent
        .compact_session(
            &mut messages,
            CompactRequest::new(CompactionTrigger::Manual),
            CancellationToken::new(),
        )
        .await
        .expect("compaction");

    let announced = recorder
        .events()
        .into_iter()
        .find_map(|event| match event {
            EngineEvent::Compacted { record, .. } => Some(record),
            _ => None,
        })
        .expect("the compaction was announced");
    let Some(meka_base::conversation::Event::CompactBoundary { record, .. }) =
        messages.events().iter().find(|event| {
            matches!(
                event,
                meka_base::conversation::Event::CompactBoundary { .. }
            )
        })
    else {
        panic!("a boundary");
    };
    assert_eq!(
        *record, announced,
        "the boundary records what was announced"
    );
    assert_eq!(record.written_summary, "what I was doing");
    let blocks: Vec<&ContentBlock> = record
        .checkpoint
        .iter()
        .flat_map(|round| &round.message.content)
        .collect();
    assert!(
        blocks.iter().any(|block| matches!(
            block,
            ContentBlock::Thinking { parts, opaque: Some(_), .. }
                if meka_base::conversation::reasoning_text(parts) == "saving the note first"
        )),
        "the reasoning is kept as returned: {blocks:?}"
    );
    assert!(
        record
            .checkpoint
            .iter()
            .filter(|round| round.message.role == Role::Assistant)
            .all(|round| round.reply.is_some()),
        "each reply keeps what its provider said about it"
    );
    assert!(
        blocks.iter().any(
            |block| matches!(block, ContentBlock::ToolUse { name, .. } if name == "memory_write")
        ) && blocks
            .iter()
            .any(|block| matches!(block, ContentBlock::ToolResult { tool_use_id, .. } if tool_use_id == "call-1")),
        "the call and its result are recorded: {blocks:?}"
    );
}

/// A compaction that fails leaves its rounds on record: the checkpoint's, with each reply's
/// record, the memories they wrote, the summarizer's replies and what it failed on, in a row
/// of its own that changes nothing the model sees.
#[tokio::test]
async fn a_compaction_that_fails_leaves_its_rounds_on_record() {
    let provider = Arc::new(MockProvider::from_rounds(vec![
        vec![
            MockEvent::ToolUseStart {
                id: "call-1".to_string(),
                name: "memory_write".to_string(),
            },
            MockEvent::ToolUseEnd {
                input: serde_json::json!({"name": "note"}),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::ToolUse,
            },
        ],
        text_round("done, without handing anything in"),
        vec![MockEvent::MessageEnd {
            stop_reason: MockStopReason::EndTurn,
        }],
        vec![MockEvent::MessageEnd {
            stop_reason: MockStopReason::EndTurn,
        }],
    ]));
    let registry = meka_tools::ToolRegistry::for_test(vec![Arc::new(StubTool {
        name: "memory_write".to_string(),
        calls: Arc::new(std::sync::Mutex::new(Vec::new())),
    })]);
    let (agent, store) = agent_with_registry_and_checkpoint(provider, registry).await;
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create session");
    agent.cells().session_id.set(session_id);
    let mut messages = conversation();
    let before = messages.as_slice().to_vec();
    let outcome = agent
        .compact_session(
            &mut messages,
            CompactRequest::new(CompactionTrigger::Manual),
            CancellationToken::new(),
        )
        .await;
    assert!(outcome.is_err(), "{outcome:?}");
    assert_eq!(
        messages.as_slice(),
        before.as_slice(),
        "the window is as it was"
    );
    let failure = store
        .load_events_with_timestamps_for_test(session_id)
        .await
        .expect("load")
        .into_iter()
        .find_map(|(_, event)| match event {
            meka_base::conversation::Event::CompactionFailed(failure) => Some(failure),
            _ => None,
        })
        .expect("the failure is on record");
    assert_eq!(failure.memories_written, ["note"]);
    assert_eq!(failure.checkpoint.len(), 3, "{failure:?}");
    assert!(failure.checkpoint[0].reply.is_some());
    assert_eq!(failure.summarizer.len(), 2, "{failure:?}");
    assert!(failure.error.is_some());
    assert_eq!(failure.trigger, CompactionTrigger::Manual);
}

/// A compaction whose boundary the store cannot save fails, and the failure the store does
/// save keeps its rounds, as every other failure's does.
#[tokio::test]
async fn a_compaction_whose_boundary_cannot_be_saved_keeps_its_rounds() {
    let temp = tempfile::tempdir().expect("tempdir");
    let path = temp.path().join("meka.db");
    let provider = Arc::new(MockProvider::from_rounds(vec![vec![
        MockEvent::ToolUseStart {
            id: "call-1".to_string(),
            name: "context_replace".to_string(),
        },
        MockEvent::ToolUseEnd {
            input: serde_json::json!({"summary": "done"}),
        },
        MockEvent::MessageEnd {
            stop_reason: MockStopReason::ToolUse,
        },
    ]]));
    let (mut agent, store) = crate::tests::agent_at_for_test(provider, &path).await;
    agent.options.compact_checkpoint = true;
    agent.set_context_window_for_test(40_000);
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create session");
    agent.cells().session_id.set(session_id);
    // A real failure on the real write path: the boundary's row alone is refused.
    rusqlite::Connection::open(&path)
        .expect("second connection")
        .execute_batch(
            "CREATE TRIGGER no_boundary BEFORE INSERT ON messages \
                 WHEN NEW.kind = 'compact_boundary' BEGIN SELECT RAISE(ABORT, 'refused'); END;",
        )
        .expect("the trigger");
    let mut messages = conversation();
    let outcome = agent
        .compact_session(
            &mut messages,
            CompactRequest::new(CompactionTrigger::Manual),
            CancellationToken::new(),
        )
        .await;
    assert!(outcome.is_err(), "{outcome:?}");
    let failure = store
        .load_events_with_timestamps_for_test(session_id)
        .await
        .expect("load")
        .into_iter()
        .find_map(|(_, event)| match event {
            meka_base::conversation::Event::CompactionFailed(failure) => Some(failure),
            _ => None,
        })
        .expect("the failure is on record");
    assert!(
        failure.checkpoint.iter().any(|round| round.reply.is_some()),
        "{failure:?}"
    );
}

/// The record keeps every call as the model made it, the one that hands the summary in
/// included, and every result Meka sent back, by its place, so a provider that numbers the
/// calls of a round alike keeps each call's result.
#[tokio::test]
async fn a_checkpoint_record_keeps_every_call_and_result_as_they_happened() {
    let provider = Arc::new(MockProvider::from_rounds(vec![vec![
        MockEvent::ToolUseStart {
            id: "call-1".to_string(),
            name: "memory_write".to_string(),
        },
        MockEvent::ToolUseEnd {
            input: serde_json::json!({"name": "note"}),
        },
        MockEvent::ToolUseStart {
            id: "call-1".to_string(),
            name: "context_replace".to_string(),
        },
        MockEvent::ToolUseEnd {
            input: serde_json::json!({"summary": "done"}),
        },
        MockEvent::MessageEnd {
            stop_reason: MockStopReason::ToolUse,
        },
    ]]));
    let registry = meka_tools::ToolRegistry::for_test(vec![Arc::new(StubTool {
        name: "memory_write".to_string(),
        calls: Arc::new(std::sync::Mutex::new(Vec::new())),
    })]);
    let (agent, store) = agent_with_registry_and_checkpoint(provider, registry).await;
    let mut messages = conversation();
    agent.cells().session_id.set(
        store
            .create_session(None, "test-profile".to_string())
            .await
            .expect("create session"),
    );
    agent
        .compact_session(
            &mut messages,
            CompactRequest::new(CompactionTrigger::Manual),
            CancellationToken::new(),
        )
        .await
        .expect("compaction");
    let Some(meka_base::conversation::Event::CompactBoundary { record, .. }) =
        messages.events().iter().find(|event| {
            matches!(
                event,
                meka_base::conversation::Event::CompactBoundary { .. }
            )
        })
    else {
        panic!("a boundary");
    };
    let blocks: Vec<&ContentBlock> = record
        .checkpoint
        .iter()
        .flat_map(|round| &round.message.content)
        .collect();
    let calls: Vec<&str> = blocks
        .iter()
        .filter_map(|block| match block {
            ContentBlock::ToolUse { name, .. } => Some(name.as_str()),
            _ => None,
        })
        .collect();
    let results: Vec<String> = blocks
        .iter()
        .filter_map(|block| match block {
            ContentBlock::ToolResult { content, .. } => Some(
                content
                    .iter()
                    .filter_map(|part| match part {
                        ToolResultContent::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<String>(),
            ),
            _ => None,
        })
        .collect();
    assert_eq!(calls, vec!["memory_write", "context_replace"], "{blocks:?}");
    assert_eq!(results.len(), 2, "{blocks:?}");
    assert_eq!(results[0], "stub ran", "{blocks:?}");
}

/// The checkpoint's request is the turn's: the whole catalog, tools outside its allow-list
/// included, and the images the conversation holds. That is what lets the provider answer it
/// from the turn's cached prefix rather than re-read the conversation; what the checkpoint may
/// call is decided at dispatch.
#[tokio::test]
async fn the_checkpoint_request_carries_the_turns_catalog_and_images() {
    let provider = Arc::new(MockProvider::from_rounds(vec![replace_round(
        "summary", None,
    )]));
    let registry = meka_tools::ToolRegistry::for_test(vec![Arc::new(StubTool {
        name: "shell_execute".to_string(),
        calls: Arc::new(std::sync::Mutex::new(Vec::new())),
    })]);
    let (agent, store) = agent_with_registry_and_checkpoint(provider.clone(), registry).await;
    let mut messages = conversation();
    messages.append(Message::user_with_images("and this", vec![
        meka_base::image::ImageSource::Base64 {
            media_type: "image/png".to_string(),
            data: "QUJD".to_string(),
        },
    ]));
    let outcome = compact(
        &agent,
        &store,
        &mut messages,
        CompactRequest::new(CompactionTrigger::Manual),
    )
    .await;
    assert_eq!(outcome.source, CompactionSource::Checkpoint);

    let expected: Vec<String> = agent
        .tool_registry
        .active_tools(&[])
        .definitions
        .into_iter()
        .map(|definition| definition.name)
        .collect();
    assert!(
        expected.iter().any(|name| name == "shell_execute"),
        "the catalog holds a tool outside the allow-list, or the test proves nothing"
    );
    assert_eq!(
        provider.completion_tools()[0],
        expected,
        "the checkpoint's catalog is the turn's"
    );
    let sent = &provider.completions()[0];
    assert!(
        sent.iter()
            .flat_map(|message| message.content.iter())
            .any(|block| matches!(block, ContentBlock::Image { .. })),
        "the images go as they are"
    );
}

/// A tool the request carries but the checkpoint does not admit is refused with a result the
/// model can read, and the checkpoint goes on to its submission: the catalog is the turn's for
/// the cache's sake, and the allow-list holds at dispatch.
#[tokio::test]
async fn a_call_outside_the_allow_list_is_refused_at_dispatch() {
    let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider = Arc::new(MockProvider::from_rounds(vec![
        vec![
            MockEvent::ToolUseStart {
                id: "call-1".to_string(),
                name: "shell_execute".to_string(),
            },
            MockEvent::ToolUseEnd {
                input: serde_json::json!({}),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::ToolUse,
            },
        ],
        replace_round("summary", None),
    ]));
    let registry = meka_tools::ToolRegistry::for_test(vec![Arc::new(StubTool {
        name: "shell_execute".to_string(),
        calls: calls.clone(),
    })]);
    let (agent, store) = agent_with_registry_and_checkpoint(provider.clone(), registry).await;
    let mut messages = conversation();
    let outcome = compact(
        &agent,
        &store,
        &mut messages,
        CompactRequest::new(CompactionTrigger::Manual),
    )
    .await;
    assert_eq!(outcome.source, CompactionSource::Checkpoint);
    assert!(
        calls.lock().expect("calls").is_empty(),
        "the refused tool never ran"
    );

    let completions = provider.completions();
    let answer = completions[1]
        .last()
        .expect("the refusal went back to the model");
    let (is_error, content) = answer
        .content
        .iter()
        .find_map(|block| match block {
            ContentBlock::ToolResult {
                is_error, content, ..
            } => Some((*is_error, content.clone())),
            _ => None,
        })
        .expect("a tool result");
    assert!(is_error);
    let text: String = content
        .iter()
        .filter_map(|item| match item {
            meka_base::conversation::ToolResultContent::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert!(text.contains("not available during a checkpoint"), "{text}");
}

/// A checkpoint whose one call, `id` to the tool `name`, sends `input`, then hands in its
/// summary.
fn a_checkpoint_calling(id: &str, name: &str, input: serde_json::Value) -> MockProvider {
    MockProvider::from_rounds(vec![
        vec![
            MockEvent::ToolUseStart {
                id: id.to_string(),
                name: name.to_string(),
            },
            MockEvent::ToolUseEnd { input },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::ToolUse,
            },
        ],
        replace_round("what was found is kept", None),
    ])
}

/// The results a compaction's checkpoint recorded for the call `id`.
fn checkpoint_results<'a>(
    record: &'a CompactionRecord,
    id: &str,
) -> Vec<&'a [meka_base::conversation::ToolResultContent]> {
    record
        .checkpoint
        .iter()
        .flat_map(|round| round.message.content.iter())
        .filter_map(|block| match block {
            ContentBlock::ToolResult {
                tool_use_id,
                content,
                ..
            } if tool_use_id == id => Some(content.as_slice()),
            _ => None,
        })
        .collect()
}

/// A checkpoint call that names an entry has its output saved there and reads the reference to
/// it, as a round's call does: the request offers the parameter, and the checkpoint is where
/// material is saved to outlive the window it replaces.
#[tokio::test]
async fn a_checkpoint_call_that_names_an_entry_saves_its_output_there() {
    let provider = Arc::new(a_checkpoint_calling(
        "search-1",
        "file_search",
        serde_json::json!({"regex": "TODO", "scratchpad": "kept"}),
    ));
    let registry = meka_tools::ToolRegistry::for_test(vec![Arc::new(StubTool {
        name: "file_search".to_string(),
        calls: Arc::new(std::sync::Mutex::new(Vec::new())),
    })]);
    let (agent, store) = agent_with_registry_and_checkpoint(provider, registry).await;
    let mut messages = conversation();

    let record = compact(
        &agent,
        &store,
        &mut messages,
        CompactRequest::new(CompactionTrigger::Requested),
    )
    .await;

    assert_eq!(record.source, CompactionSource::Checkpoint);
    let session_id = agent.session_id().expect("a session");
    assert_eq!(
        store
            .load_scratchpad_entry(session_id, "kept")
            .await
            .expect("read")
            .as_deref(),
        Some("stub ran"),
        "the output went to the entry the call named"
    );
    let results = checkpoint_results(&record, "search-1");
    let [content] = results.as_slice() else {
        panic!("one result for the call: {results:?}");
    };
    let text = ContentBlock::tool_result_text_content(content);
    assert!(
        text.contains("scratchpad entry 'kept'") && !text.contains("stub ran"),
        "{text}"
    );
}

/// A checkpoint call that names an entry a parent lent read-only is refused as a round's call
/// is: nothing is written under the parent's name, and the output stays with the refusal
/// beside it.
#[tokio::test]
async fn a_checkpoint_call_that_names_a_lent_entry_keeps_its_output_and_says_why() {
    let provider = Arc::new(a_checkpoint_calling(
        "search-1",
        "memory_search",
        serde_json::json!({"query": "notes", "scratchpad": "lent"}),
    ));
    // A sub-agent's registry, the one kind a parent lends entries to. It holds no memory tools
    // at this level, so the stub takes the name.
    let registry = meka_tools::ToolRegistry::build_for_subagent(
        &meka_tools::session::SessionMaterials::for_test(Store::for_test().await),
        &meka_tools::session::SessionCells::for_test(
            meka_base::permission::SharedPermission::new(
                meka_base::permission::Permission::Read,
                meka_base::permission::EnabledPermissions::ALL,
            ),
            meka_base::workspace::cwd_for_test(),
            meka_base::workspace::roots_for_test(),
        ),
        meka_tools::RegistryScope {
            tool_scope: meka_tools::ToolScope::default(),
            memory_access: meka_base::config::MemoryAccess::None,
            parent_session_id: None,
            inherited_scratchpad_names: vec!["lent".to_string()],
            context_ceiling_percent: 80,
            auto_compact: false,
        },
    )
    .expect("a sub-agent's registry");
    registry
        .register_for_test(Arc::new(StubTool {
            name: "memory_search".to_string(),
            calls: Arc::new(std::sync::Mutex::new(Vec::new())),
        }))
        .expect("register stub");
    let (agent, store) = agent_with_registry_and_checkpoint(provider, registry).await;
    let mut messages = conversation();

    let record = compact(
        &agent,
        &store,
        &mut messages,
        CompactRequest::new(CompactionTrigger::Requested),
    )
    .await;

    let session_id = agent.session_id().expect("a session");
    assert_eq!(
        store
            .load_scratchpad_entry(session_id, "lent")
            .await
            .expect("read"),
        None,
        "nothing is written under the lent name"
    );
    let results = checkpoint_results(&record, "search-1");
    let [content] = results.as_slice() else {
        panic!("one result for the call: {results:?}");
    };
    let text = ContentBlock::tool_result_text_content(content);
    assert!(
        text.contains("stub ran") && text.contains("inherited read-only"),
        "{text}"
    );
}

/// A checkpoint call whose tool keeps its result inline reads it inline whatever entry it
/// names: `scratchpad_write` leaves what it wrote in the entry it named and reads its own
/// acknowledgement.
#[tokio::test]
async fn a_checkpoint_call_whose_tool_keeps_its_result_inline_is_not_redirected() {
    let provider = Arc::new(a_checkpoint_calling(
        "write-1",
        "scratchpad_write",
        serde_json::json!({"name": "x", "content": "the real content", "scratchpad": "x"}),
    ));
    let (mut agent, store) = agent_with_registry_and_checkpoint(
        provider,
        meka_tools::ToolRegistry::for_test(Vec::new()),
    )
    .await;
    agent.tool_registry = meka_tools::ToolRegistry::build_default_for_test(
        &meka_tools::session::SessionMaterials {
            skills: meka_base::skills::SkillCache::disabled(),
            memories: meka_store::memory::MemoryStore::disabled(),
            ..meka_tools::session::SessionMaterials::for_test(store.clone())
        },
        agent.cells(),
        &agent.options,
        meka_tools::subagent::no_children_for_test(),
    )
    .expect("the production registry");
    let mut messages = conversation();

    let record = compact(
        &agent,
        &store,
        &mut messages,
        CompactRequest::new(CompactionTrigger::Requested),
    )
    .await;

    assert_eq!(record.source, CompactionSource::Checkpoint);
    let session_id = agent.session_id().expect("a session");
    assert_eq!(
        store
            .load_scratchpad_entry(session_id, "x")
            .await
            .expect("read")
            .as_deref(),
        Some("the real content")
    );
    let results = checkpoint_results(&record, "write-1");
    let [content] = results.as_slice() else {
        panic!("one result for the call: {results:?}");
    };
    let text = ContentBlock::tool_result_text_content(content);
    assert!(
        text.contains("Stored 16 bytes") && !text.contains("Output saved"),
        "{text}"
    );
}

/// The checkpoint's own `context_replace` hands the summary in, and its acknowledgement is no
/// output to put aside: a `scratchpad` argument on it writes nothing, so the entry of that
/// name keeps what it held and the summary is taken as written.
#[tokio::test]
async fn a_summary_handed_in_with_a_scratchpad_argument_overwrites_no_entry() {
    let provider = Arc::new(MockProvider::from_rounds(vec![vec![
        MockEvent::ToolUseStart {
            id: "call-1".to_string(),
            name: "context_replace".to_string(),
        },
        MockEvent::ToolUseEnd {
            input: serde_json::json!({"summary": "the summary itself", "scratchpad": "notes"}),
        },
        MockEvent::MessageEnd {
            stop_reason: MockStopReason::ToolUse,
        },
    ]]));
    let (agent, store) = agent_with_registry_and_checkpoint(
        provider,
        meka_tools::ToolRegistry::for_test(Vec::new()),
    )
    .await;
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create session");
    agent.cells().session_id.set(session_id);
    store
        .save_scratchpad_entry(session_id, "notes", "what the model kept")
        .await
        .expect("seed the entry");
    let mut messages = conversation();

    let record = agent
        .compact_session(
            &mut messages,
            CompactRequest::new(CompactionTrigger::Requested),
            CancellationToken::new(),
        )
        .await
        .expect("the compaction lands");

    assert_eq!(record.source, CompactionSource::Checkpoint);
    assert!(the_summary_message(&messages).contains("the summary itself"));
    assert_eq!(
        store
            .load_scratchpad_entry(session_id, "notes")
            .await
            .expect("read")
            .as_deref(),
        Some("what the model kept"),
        "the acknowledgement was saved over the entry"
    );
}

async fn agent_with_registry_and_checkpoint(
    provider: Arc<dyn Provider>,
    registry: meka_tools::ToolRegistry,
) -> (Agent, Store) {
    let (mut agent, store) = agent_with_registry_for_test(provider, registry).await;
    agent.options.compact_checkpoint = true;
    agent.set_context_window_for_test(40_000);
    (agent, store)
}

async fn agent_with_checkpoint(provider: Arc<dyn Provider>, checkpoint: bool) -> (Agent, Store) {
    let (mut agent, store) = agent_for_test(provider).await;
    agent.options.compact_checkpoint = checkpoint;
    agent.set_context_window_for_test(40_000);
    (agent, store)
}

async fn compact(
    agent: &Agent,
    store: &Store,
    messages: &mut Conversation,
    request: CompactRequest,
) -> CompactionRecord {
    agent.cells().session_id.set(
        store
            .create_session(None, "test-profile".to_string())
            .await
            .expect("create session"),
    );
    agent
        .compact_session(messages, request, CancellationToken::new())
        .await
        .expect("compaction")
}

/// A running turn's rounds, each large enough that the tail budget holds only a few.
fn a_turn_in_progress(prompt: &str, rounds: usize) -> Conversation {
    let mut messages = Conversation::new();
    for round in 0..2 {
        messages.append(Message::user(format!("earlier question {round}")));
        messages.append(Message::assistant_text(format!("earlier answer {round}")));
    }
    messages.append(Message::user(prompt));
    for _ in 0..rounds {
        messages.append(assistant_tool_use());
        messages.append(Message {
            role: Role::User,
            content: vec![ContentBlock::ToolResult {
                tool_use_id: "call-1".to_string(),
                content: vec![meka_base::conversation::ToolResultContent::Text {
                    text: "x".repeat(5_000),
                }],
                is_error: false,
                display: None,
            }],
            provider_fields: None,
        });
    }
    messages
}

/// The summary message a compaction left at the head of the window.
fn the_summary_message(messages: &Conversation) -> String {
    messages
        .as_slice()
        .first()
        .expect("a compacted conversation opens on its summary")
        .wire_text()
}

/// A compaction inside a turn cuts it at a round, and the prompt then sits in the head. The
/// summary message carries it as the user wrote it, and says the kept rounds follow, so the
/// turn continues against the request rather than a paraphrase of it.
#[tokio::test]
async fn a_compaction_inside_a_turn_quotes_the_request_it_is_answering() {
    let provider: Arc<dyn Provider> =
        Arc::new(MockProvider::from_rounds(vec![text_round("the summary")]));
    let (agent, store) = agent_with_checkpoint(provider, false).await;
    let prompt = "Read the entry to the end, then reply with exactly two lines.";
    let mut messages = a_turn_in_progress(prompt, 6);

    compact(
        &agent,
        &store,
        &mut messages,
        CompactRequest::new(CompactionTrigger::Reactive).answering(Some(prompt.to_string())),
    )
    .await;

    let summary = the_summary_message(&messages);
    assert!(
        summary.contains("[The request this turn is answering, as the user wrote it]"),
        "{summary}"
    );
    assert!(summary.contains(prompt), "{summary}");
    assert!(
        summary.contains("Your most recent rounds follow, kept as they were."),
        "{summary}"
    );
    assert_eq!(
        messages.as_slice()[1].role,
        Role::Assistant,
        "the kept tail opens on a call, so the prompt was the summary's to carry"
    );
}

/// Every line of the request a summary quotes is behind the quote mark, as a received message's
/// are, so a line of it shaped like one of the summary's headings is not read as one.
#[tokio::test]
async fn the_request_a_summary_quotes_cannot_open_a_section_of_it() {
    let provider: Arc<dyn Provider> =
        Arc::new(MockProvider::from_rounds(vec![text_round("the summary")]));
    let (agent, store) = agent_with_checkpoint(provider, false).await;
    let prompt = "Tidy the list below.\n[Checklist]\n1. ship it";
    let mut messages = a_turn_in_progress(prompt, 6);

    compact(
        &agent,
        &store,
        &mut messages,
        CompactRequest::new(CompactionTrigger::Reactive).answering(Some(prompt.to_string())),
    )
    .await;

    let summary = the_summary_message(&messages);
    assert!(
        summary.contains("> Tidy the list below.\n> [Checklist]\n> 1. ship it"),
        "the request is quoted line by line: {summary}"
    );
    assert!(
        !summary.lines().any(|line| line == "[Checklist]"),
        "no line of the request stands as a heading: {summary}"
    );
}

/// A kept tail can open on a plain user message that is not the prompt: the nudge the loop
/// appends after a thinking-only reply. The request is still in the head then, and judging
/// "the prompt survived" by the tail's first role would drop the quote exactly where it is
/// needed.
#[tokio::test]
async fn a_nudge_at_the_head_of_the_tail_does_not_stand_in_for_the_request() {
    let provider: Arc<dyn Provider> =
        Arc::new(MockProvider::from_rounds(vec![text_round("the summary")]));
    let (agent, store) = agent_with_checkpoint(provider, false).await;
    let prompt = "Read the entry to the end, then reply with exactly two lines.";
    let mut messages = a_turn_in_progress(prompt, 2);
    messages.append(Message::nudge_message(
        meka_base::conversation::NudgeKind::VisibleReply,
        meka_base::conversation::THINKING_ONLY_NUDGE,
    ));
    // Large enough that the nudge plus these two rounds clear the tail budget's floor, so the
    // window below sets the budget exactly.
    for _ in 0..2 {
        messages.append(assistant_tool_use());
        messages.append(Message {
            role: Role::User,
            content: vec![ContentBlock::ToolResult {
                tool_use_id: "call-1".to_string(),
                content: vec![meka_base::conversation::ToolResultContent::Text {
                    text: "x".repeat(10_000),
                }],
                is_error: false,
                display: None,
            }],
            provider_fields: None,
        });
    }
    // Room for the nudge and the two rounds after it, and not the round before.
    let budget: u64 = messages.as_slice()[messages.len() - 5..]
        .iter()
        .map(meka_base::tokens::estimate_message)
        .sum();
    // The tail takes two thirds of a tenth of the window, with integer division at each step,
    // so the window that reproduces the budget exactly is found rather than computed.
    let window = (budget * 15 - 30..=budget * 15 + 30)
        .find(|window| compaction_tail_budget(*window) == budget)
        .expect("a window whose tail budget is exactly this one");
    let (_, tail) = compute_compaction_split(messages.as_slice(), budget);
    assert!(
        tail.first().is_some_and(Message::is_nudge),
        "the fixture must put the nudge at the head of the tail"
    );
    agent.set_context_window_for_test(window);

    compact(
        &agent,
        &store,
        &mut messages,
        CompactRequest::new(CompactionTrigger::Reactive).answering(Some(prompt.to_string())),
    )
    .await;

    let summary = the_summary_message(&messages);
    assert!(
        summary.contains("[The request this turn is answering, as the user wrote it]")
            && summary.contains(prompt),
        "{summary}"
    );
}

/// The same turn compacted at its start, with no request in flight, quotes nothing: the
/// previous turn's request is finished and the summary's to tell.
#[tokio::test]
async fn a_compaction_between_turns_quotes_no_request() {
    let provider: Arc<dyn Provider> =
        Arc::new(MockProvider::from_rounds(vec![text_round("the summary")]));
    let (agent, store) = agent_with_checkpoint(provider, false).await;
    let mut messages = a_turn_in_progress("a request that has been answered", 6);
    messages.append(Message::assistant_text("done"));

    compact(
        &agent,
        &store,
        &mut messages,
        CompactRequest::new(CompactionTrigger::Reactive),
    )
    .await;

    let summary = the_summary_message(&messages);
    assert!(
        !summary.contains("[The request this turn is answering"),
        "{summary}"
    );
}

/// The open checklist goes into the summary verbatim, from the cell, since the calls that
/// built it are what the summary replaces, and onto the boundary, which is where a replay
/// starts after it, with what a deferred item waits on, so a report arriving after the
/// compaction still finds the item on its task; an empty list adds nothing to either.
#[tokio::test]
async fn a_compaction_copies_the_open_checklist_into_the_summary_and_onto_the_boundary() {
    use meka_base::checklist::ChecklistState;

    let provider: Arc<dyn Provider> = Arc::new(MockProvider::from_rounds(vec![
        text_round("the summary"),
        text_round("the summary again"),
    ]));
    let (agent, store) = agent_with_checkpoint(provider, false).await;
    let mut messages = a_turn_in_progress("a request that has been answered", 6);
    // The list as the model built it, recorded in the conversation the way every list is,
    // so the cell and the log agree as they do live.
    let call = |id: &str, name: &str, input: serde_json::Value| Message {
        role: Role::Assistant,
        content: vec![ContentBlock::ToolUse {
            id: id.to_string(),
            name: name.to_string(),
            input,
            unparsed: None,
            provider_fields: None,
        }],
        provider_fields: None,
    };
    let result = |id: &str| Message {
        role: Role::User,
        content: vec![ContentBlock::ToolResult {
            tool_use_id: id.to_string(),
            content: vec![meka_base::conversation::ToolResultContent::Text {
                text: "ok".to_string(),
            }],
            is_error: false,
            display: None,
        }],
        provider_fields: None,
    };
    messages.append(call(
        "add-1",
        "checklist_add",
        serde_json::json!({"items": ["finish the report", "read the build log"]}),
    ));
    messages.append(result("add-1"));
    messages.append(call(
        "edit-1",
        "checklist_edit",
        serde_json::json!({
            "id": 2, "status": "deferred", "reason": "building", "task": "1a2b3c4d"
        }),
    ));
    messages.append(result("edit-1"));
    messages.append(Message::assistant_text("done"));
    agent.hydrate_checklist(&messages).await;
    let live = agent.cells.checklist.get();
    assert_eq!(live.items.len(), 2);

    compact(
        &agent,
        &store,
        &mut messages,
        CompactRequest::new(CompactionTrigger::Reactive),
    )
    .await;

    let summary = the_summary_message(&messages);
    assert!(
        summary.contains(
            "[Checklist]\n\n- 1 (pending): finish the report\n- 2 (deferred until task \
                 1a2b3c4d reports: building): read the build log"
        ),
        "{summary}"
    );
    assert_eq!(
        meka_tools::checklist::replay_checklist(&messages),
        live,
        "the boundary and the kept tail replay to the list as it stood, task included"
    );
    assert_eq!(agent.cells.checklist.get(), live);
    assert_eq!(live.items[1].reason.as_deref(), Some("building"));
    assert_eq!(live.items[1].task.as_deref(), Some("1a2b3c4d"));

    agent.cells.checklist.replace(ChecklistState::default());
    messages.append(Message::user("and then"));
    messages.append(Message::assistant_text("ok"));
    compact(
        &agent,
        &store,
        &mut messages,
        CompactRequest::new(CompactionTrigger::Reactive),
    )
    .await;
    assert!(
        !the_summary_message(&messages).contains("[Checklist]"),
        "{}",
        the_summary_message(&messages)
    );
}

/// The summary's copy is a list the model reads like any other, so an item deferred on a task
/// that has reported is copied open again, as the turn's end holds it.
#[tokio::test]
async fn a_compaction_copies_an_item_whose_task_has_reported_as_open_again() {
    use meka_base::task::{BackgroundTask, TaskStatus};

    let provider: Arc<dyn Provider> =
        Arc::new(MockProvider::from_rounds(vec![text_round("the summary")]));
    let (agent, store) = agent_with_checkpoint(provider, false).await;
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("a session");
    agent.cells().session_id.set(session_id);
    let task_id = "1a2b3c4d-0000-4000-8000-000000000000";
    store
        .background_store()
        .start_background_task(&BackgroundTask {
            id: task_id.to_string(),
            session_id,
            tool: "shell_execute".to_string(),
            label: "make".to_string(),
            status: TaskStatus::Running,
            outcome: None,
            scratchpad_entry: None,
            started_at: chrono::Utc::now(),
            finished_at: None,
            announced_at: None,
            delivered_at: None,
            subagent_id: None,
        })
        .await
        .expect("a task");
    let mut messages = a_turn_in_progress("a request that has been answered", 6);
    for (id, name, input) in [
        (
            "add-1",
            "checklist_add",
            serde_json::json!({"items": ["read the build log"]}),
        ),
        (
            "edit-1",
            "checklist_edit",
            serde_json::json!({
                "id": 1, "status": "deferred", "reason": "building", "task": "1a2b3c4d"
            }),
        ),
    ] {
        messages.append(Message {
            role: Role::Assistant,
            content: vec![ContentBlock::ToolUse {
                id: id.to_string(),
                name: name.to_string(),
                input,
                unparsed: None,
                provider_fields: None,
            }],
            provider_fields: None,
        });
        messages.append(Message {
            role: Role::User,
            content: vec![ContentBlock::ToolResult {
                tool_use_id: id.to_string(),
                content: vec![meka_base::conversation::ToolResultContent::Text {
                    text: "ok".to_string(),
                }],
                is_error: false,
                display: None,
            }],
            provider_fields: None,
        });
    }
    messages.append(Message::assistant_text("done"));
    agent.hydrate_checklist(&messages).await;
    store
        .background_store()
        .finish_background_task(task_id, TaskStatus::Completed, None, None)
        .await
        .expect("the task ends");
    store
        .background_store()
        .mark_background_tasks_delivered(&[task_id.to_string()])
        .await
        .expect("the task reports");

    agent
        .compact_session(
            &mut messages,
            CompactRequest::new(CompactionTrigger::Reactive),
            CancellationToken::new(),
        )
        .await
        .expect("compaction");

    let summary = the_summary_message(&messages);
    assert!(
        summary.contains(
            "[Checklist]\n\n- 1 (task 1a2b3c4d finished, so this item is open again; was \
                 deferred: building): read the build log"
        ),
        "{summary}"
    );
}

/// The boundary carries the list as it stood before the kept tail, because the replay that
/// recovers the list starts there and applies the tail's calls after it. A boundary holding
/// the live list, which those calls already built, has the tail's add applied twice and its
/// edit refused: items the model never saw ids for, and a turn held open for them.
#[tokio::test]
async fn a_compaction_whose_kept_tail_holds_checklist_calls_does_not_apply_them_twice() {
    let provider: Arc<dyn Provider> =
        Arc::new(MockProvider::from_rounds(vec![text_round("the summary")]));
    let (agent, store) = agent_with_checkpoint(provider, false).await;
    let mut messages = Conversation::new();
    // A head of rounds each wider than the tail budget at its floor, then a tail of two
    // checklist rounds and a reply, so the kept tail is exactly those five messages.
    for round in 0..4 {
        messages.append(Message::user("q ".repeat(20_000)));
        messages.append(Message::assistant_text(format!(
            "earlier answer {round} {}",
            "a ".repeat(20_000)
        )));
    }
    let call = |id: &str, name: &str, input: serde_json::Value| Message {
        role: Role::Assistant,
        content: vec![ContentBlock::ToolUse {
            id: id.to_string(),
            name: name.to_string(),
            input,
            unparsed: None,
            provider_fields: None,
        }],
        provider_fields: None,
    };
    let result = |id: &str| Message {
        role: Role::User,
        content: vec![ContentBlock::ToolResult {
            tool_use_id: id.to_string(),
            content: vec![meka_base::conversation::ToolResultContent::Text {
                text: "ok".to_string(),
            }],
            is_error: false,
            display: None,
        }],
        provider_fields: None,
    };
    messages.append(call(
        "add-1",
        "checklist_add",
        serde_json::json!({"items": ["a", "b"]}),
    ));
    messages.append(result("add-1"));
    messages.append(call(
        "edit-1",
        "checklist_edit",
        serde_json::json!({"id": 1, "status": "completed"}),
    ));
    messages.append(result("edit-1"));
    messages.append(Message::assistant_text("a is done"));
    agent.hydrate_checklist(&messages).await;
    let before = agent.cells.checklist.get();
    assert_eq!(
        before
            .items
            .iter()
            .map(|item| (item.id, item.text.as_str()))
            .collect::<Vec<_>>(),
        vec![(2, "b")]
    );
    // The smallest window: its tail budget is the floor, which holds the five small tail
    // messages and not the round before them.
    let window = 40_000;
    let (_, tail) = compute_compaction_split(messages.as_slice(), compaction_tail_budget(window));
    assert_eq!(tail.len(), 5, "the fixture keeps both checklist rounds");
    agent.set_context_window_for_test(window);

    compact(
        &agent,
        &store,
        &mut messages,
        CompactRequest::new(CompactionTrigger::Reactive),
    )
    .await;

    let (boundary, _) = messages.checklist_baseline();
    assert!(
        boundary.items.is_empty(),
        "the boundary holds the list as of the head, before the tail's add: {boundary:?}"
    );
    assert_eq!(
        meka_tools::checklist::replay_checklist(&messages),
        before,
        "the replay from the boundary over the kept tail is the live list"
    );
    assert_eq!(agent.cells.checklist.get(), before);
    assert!(
        the_summary_message(&messages).contains("[Checklist]\n\n- 2 (pending): b"),
        "and the summary shows the list as it stands"
    );
}

/// When the kept tail opens on the prompt itself, the request is already in the window and is
/// not quoted a second time.
#[tokio::test]
async fn a_request_kept_in_the_tail_is_not_quoted_again() {
    let provider: Arc<dyn Provider> =
        Arc::new(MockProvider::from_rounds(vec![text_round("the summary")]));
    let (agent, store) = agent_with_checkpoint(provider, false).await;
    // A long history the budget cannot hold, then a short turn it can, whole.
    let mut messages = Conversation::new();
    for round in 0..8 {
        messages.append(Message::user("q ".repeat(2_500)));
        messages.append(Message::assistant_text(format!("earlier answer {round}")));
    }
    let prompt = "Reply with exactly two lines.";
    messages.append(Message::user(prompt));
    messages.append(assistant_tool_use());
    messages.append(tool_result_message());

    compact(
        &agent,
        &store,
        &mut messages,
        CompactRequest::new(CompactionTrigger::Reactive).answering(Some(prompt.to_string())),
    )
    .await;

    let summary = the_summary_message(&messages);
    assert!(
        !summary.contains("[The request this turn is answering"),
        "{summary}"
    );
    assert!(
        messages
            .as_slice()
            .iter()
            .skip(1)
            .any(|message| message.role == Role::User && message.text_content() == prompt),
        "the prompt is in the kept tail: {:?}",
        messages.as_slice()
    );
}

/// A request longer than any single tool result may carry inline is quoted from both ends,
/// so a pasted document with the question at either end keeps the question.
#[test]
fn a_long_request_is_quoted_from_both_ends() {
    let short = "a short request";
    assert_eq!(quote_request(short), short);

    let long = format!("HEAD{}TAIL", "x".repeat(100_000));
    let quoted = quote_request(&long);
    assert!(quoted.starts_with("HEAD"), "{}", &quoted[..40]);
    assert!(quoted.ends_with("TAIL"), "{}", &quoted[quoted.len() - 40..]);
    assert!(
        quoted.contains("bytes of the request omitted here"),
        "{quoted}"
    );
    assert!(
        quoted.len() < meka_base::conversation::MAX_INLINE_RESULT_BYTES + 200,
        "{}",
        quoted.len()
    );
}

/// A checkpoint's `scratchpad_read` reserves on the session's gauge for a result that lands in
/// the checkpoint's own messages, never in the conversation. Whatever the compaction's outcome,
/// the charge must not survive it, or the next turn's headroom and its check against the
/// ceiling read a read that never happened.
#[tokio::test]
async fn a_checkpoints_reads_leave_no_reservation_behind() {
    use meka_provider::mock::MockStopReason;

    let provider = Arc::new(MockProvider::from_rounds(vec![
        // The checkpoint turn reads a whole entry, then the checkpoint dies.
        vec![
            MockEvent::ToolUseStart {
                id: "call-1".to_string(),
                name: "scratchpad_read".to_string(),
            },
            MockEvent::ToolUseEnd {
                input: serde_json::json!({"name": "big"}),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::ToolUse,
            },
        ],
        vec![MockEvent::Fail {
            message: "the checkpoint dies".to_string(),
        }],
        // So does the summarizer it falls back to, so the compaction fails outright.
        vec![MockEvent::Fail {
            message: "the summarizer dies".to_string(),
        }],
    ]));
    let (mut agent, store) =
        agent_with_checkpoint(Arc::clone(&provider) as Arc<dyn Provider>, true).await;
    agent.tool_registry = meka_tools::ToolRegistry::build_default_for_test(
        &meka_tools::session::SessionMaterials {
            skills: meka_base::skills::SkillCache::disabled(),
            memories: meka_store::memory::MemoryStore::disabled(),
            ..meka_tools::session::SessionMaterials::for_test(store.clone())
        },
        agent.cells(),
        &agent.options,
        meka_tools::subagent::no_children_for_test(),
    )
    .expect("registry");
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create session");
    agent.cells().session_id.set(session_id);
    store
        .save_scratchpad_entry(session_id, "big", &"x".repeat(100_000))
        .await
        .expect("save");
    let mut messages = Conversation::new();
    for round in 0..4 {
        messages.append(Message::user(format!("question {round}")));
        messages.append(Message::assistant_text(format!("answer {round}")));
    }

    agent
        .compact_session(
            &mut messages,
            CompactRequest::new(CompactionTrigger::Manual),
            CancellationToken::new(),
        )
        .await
        .expect_err("both the checkpoint and the summarizer failed");
    assert_eq!(
        provider.completions().len(),
        3,
        "the read ran inside the checkpoint before anything failed"
    );
    assert_eq!(
        agent
            .cells()
            .context_reserved
            .load(std::sync::atomic::Ordering::Relaxed),
        0,
        "the checkpoint's read must not stay charged to the conversation"
    );
}

/// An automatic compaction stopped while its summary was being written does not ask again
/// when the summary comes back with no text: the second request would be paid for and thrown
/// away.
#[tokio::test]
async fn a_stopped_compaction_does_not_ask_again_for_an_empty_summary() {
    let provider = Arc::new(MockProvider::from_rounds(vec![
        vec![
            MockEvent::Sleep { ms: 300 },
            MockEvent::ThinkingDelta {
                text: "considering".to_string(),
            },
            MockEvent::ThinkingComplete { opaque: None },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::EndTurn,
            },
        ],
        vec![
            MockEvent::Text {
                text: "the summary".to_string(),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::EndTurn,
            },
        ],
    ]));
    let (agent, store) = agent_with_checkpoint(provider.clone(), false).await;
    agent.cells().session_id.set(
        store
            .create_session(None, "test-profile".to_string())
            .await
            .expect("create session"),
    );
    let mut messages = conversation();
    let token = CancellationToken::new();
    // Fired once the summary has been asked for, so the stop lands inside the call however
    // long the way there takes.
    let stopper = tokio::spawn({
        let token = token.clone();
        let provider = provider.clone();
        async move {
            while provider.completions().is_empty() {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            token.cancel();
        }
    });
    let outcome = agent
        .compact_session(
            &mut messages,
            CompactRequest::new(CompactionTrigger::Reactive),
            token,
        )
        .await;
    stopper.await.expect("stopper");
    assert!(
        matches!(outcome, Err(MekaError::Interrupted)),
        "{outcome:?}"
    );
    assert_eq!(provider.completions().len(), 1);
}

/// A compaction after a failed save compacts what the store holds: the message memory kept and
/// the store never took is neither summarized nor kept, so the compaction does not save it
/// after all beside the inbox items its failure offered again.
#[tokio::test]
async fn a_compaction_after_a_failed_save_compacts_what_the_store_holds() {
    use meka_base::conversation::Event;
    let provider = Arc::new(MockProvider::from_rounds(vec![vec![
        MockEvent::Text {
            text: "the summary".to_string(),
        },
        MockEvent::MessageEnd {
            stop_reason: MockStopReason::EndTurn,
        },
    ]]));
    let (agent, store) = agent_with_checkpoint(provider.clone(), false).await;
    let session = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create session");
    agent.cells().session_id.set(session);
    let mut messages = conversation();
    for message in messages.as_slice() {
        store
            .save_event_marking_inbox(session, &Event::Append(message.clone()), &[], None)
            .await
            .expect("save");
    }
    messages.append(Message::user("never saved"));
    let noted: Result<()> = agent.note_save(Err(MekaError::Database("full".to_string())));
    assert!(noted.is_err());
    agent
        .compact_session(
            &mut messages,
            CompactRequest::new(CompactionTrigger::Manual),
            CancellationToken::new(),
        )
        .await
        .expect("compacts");
    let summarized = provider.completions();
    assert!(
        !summarized
            .iter()
            .flatten()
            .any(|message| message.text_content() == "never saved"),
        "not summarized"
    );
    let rows = store.load_events(session).await.expect("rows");
    assert!(
        !rows.iter().any(|event| matches!(
            event,
            Event::Append(message) if message.text_content() == "never saved"
        )),
        "not kept"
    );
}

/// A stop that lands while the summary is asked for the second time ends the compaction as
/// stopped, not as one whose summary came back empty.
#[tokio::test]
async fn a_compaction_stopped_while_asking_again_is_stopped_not_failed() {
    let thinking_only = |sleep: u64| {
        vec![
            MockEvent::Sleep { ms: sleep },
            MockEvent::ThinkingDelta {
                text: "considering".to_string(),
            },
            MockEvent::ThinkingComplete { opaque: None },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::EndTurn,
            },
        ]
    };
    let provider = Arc::new(MockProvider::from_rounds(vec![
        thinking_only(0),
        thinking_only(300),
    ]));
    let (agent, store) = agent_with_checkpoint(provider.clone(), false).await;
    agent.cells().session_id.set(
        store
            .create_session(None, "test-profile".to_string())
            .await
            .expect("create session"),
    );
    let mut messages = conversation();
    let token = CancellationToken::new();
    // Fired once the second request has been made, so the stop lands inside it.
    let stopper = tokio::spawn({
        let token = token.clone();
        let provider = provider.clone();
        async move {
            while provider.completions().len() < 2 {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            token.cancel();
        }
    });
    let outcome = agent
        .compact_session(
            &mut messages,
            CompactRequest::new(CompactionTrigger::Reactive),
            token,
        )
        .await;
    stopper.await.expect("stopper");
    assert!(
        matches!(outcome, Err(MekaError::Interrupted)),
        "{outcome:?}"
    );
    assert_eq!(provider.completions().len(), 2);
}

/// A summary that comes back with no text, all of it thinking, is asked for once more with
/// the nudge a turn gets, its reply carried ahead of it; a second empty one fails the
/// compaction rather than writing an empty summary.
#[tokio::test]
async fn a_summary_with_no_text_is_asked_for_once_more() {
    let thinking_only = || {
        vec![
            MockEvent::ThinkingDelta {
                text: "considering".to_string(),
            },
            MockEvent::ThinkingComplete { opaque: None },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::EndTurn,
            },
        ]
    };
    let provider = Arc::new(MockProvider::from_rounds(vec![thinking_only(), vec![
        MockEvent::Text {
            text: "the summary".to_string(),
        },
        MockEvent::MessageEnd {
            stop_reason: MockStopReason::EndTurn,
        },
    ]]));
    let (agent, store) = agent_with_checkpoint(provider.clone(), false).await;
    let mut messages = conversation();
    let record = compact(
        &agent,
        &store,
        &mut messages,
        CompactRequest::new(CompactionTrigger::Manual),
    )
    .await;
    assert!(record.written_summary.contains("the summary"), "{record:?}");
    let completions = provider.completions();
    assert_eq!(completions.len(), 2, "asked once more");
    let again = &completions[1];
    assert_eq!(
        again.last().and_then(Message::nudge).map(|(kind, _)| kind),
        Some(NudgeKind::VisibleReply),
        "the second request ends on the nudge: {again:?}"
    );
    assert!(
        again
            .iter()
            .rev()
            .nth(1)
            .is_some_and(|reply| reply.role == Role::Assistant),
        "the empty reply goes ahead of the nudge"
    );

    let provider = Arc::new(MockProvider::from_rounds(vec![
        thinking_only(),
        thinking_only(),
    ]));
    let (agent, store) = agent_with_checkpoint(provider.clone(), false).await;
    agent.cells().session_id.set(
        store
            .create_session(None, "test-profile".to_string())
            .await
            .expect("create session"),
    );
    let mut messages = conversation();
    let error = agent
        .compact_session(
            &mut messages,
            CompactRequest::new(CompactionTrigger::Manual),
            CancellationToken::new(),
        )
        .await
        .expect_err("two empty summaries fail it");
    assert!(error.to_string().contains("empty summary"), "{error}");
    assert_eq!(
        provider.completions().len(),
        2,
        "asked no more than once more"
    );
}

/// A summary the provider declined, twice, fails the compaction with what the provider said of
/// the stop, so the failure says why there is no summary.
#[tokio::test]
async fn a_declined_summary_fails_the_compaction_with_what_the_provider_said() {
    let declined = || {
        vec![
            MockEvent::Explanation {
                text: "Safeguards flagged this message.".to_string(),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::Refusal,
            },
        ]
    };
    let provider = Arc::new(MockProvider::from_rounds(vec![declined(), declined()]));
    let (agent, store) = agent_with_checkpoint(provider.clone(), false).await;
    agent.cells().session_id.set(
        store
            .create_session(None, "test-profile".to_string())
            .await
            .expect("create session"),
    );
    let mut messages = conversation();
    let error = agent
        .compact_session(
            &mut messages,
            CompactRequest::new(CompactionTrigger::Manual),
            CancellationToken::new(),
        )
        .await
        .expect_err("a declined summary fails it");
    assert!(
        error
            .to_string()
            .ends_with("provider returned an empty summary: Safeguards flagged this message."),
        "{error}"
    );
}

/// A summary of whitespace alone says as little as one with no text: it is asked for once more,
/// one that follows with words around its whitespace is taken, and a second blank one fails the
/// compaction with the window as it was.
#[tokio::test]
async fn a_summary_of_whitespace_alone_is_asked_for_once_more() {
    let reply = |text: &str| {
        vec![
            MockEvent::Text {
                text: text.to_string(),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::EndTurn,
            },
        ]
    };
    let provider = Arc::new(MockProvider::from_rounds(vec![
        reply(" \n\n\t"),
        reply("\n the summary \n"),
    ]));
    let (agent, store) = agent_with_checkpoint(provider.clone(), false).await;
    let mut messages = conversation();
    let record = compact(
        &agent,
        &store,
        &mut messages,
        CompactRequest::new(CompactionTrigger::Manual),
    )
    .await;
    assert!(record.written_summary.contains("the summary"), "{record:?}");
    let completions = provider.completions();
    assert_eq!(completions.len(), 2, "asked once more");
    assert_eq!(
        completions[1]
            .last()
            .and_then(Message::nudge)
            .map(|(kind, _)| kind),
        Some(NudgeKind::VisibleReply),
        "the second request ends on the nudge"
    );

    let provider = Arc::new(MockProvider::from_rounds(vec![reply("  "), reply("\n")]));
    let (agent, store) = agent_with_checkpoint(provider.clone(), false).await;
    agent.cells().session_id.set(
        store
            .create_session(None, "test-profile".to_string())
            .await
            .expect("create session"),
    );
    let mut messages = conversation();
    let before = messages.as_slice().to_vec();
    let error = agent
        .compact_session(
            &mut messages,
            CompactRequest::new(CompactionTrigger::Manual),
            CancellationToken::new(),
        )
        .await
        .expect_err("two blank summaries fail it");
    assert!(error.to_string().contains("empty summary"), "{error}");
    assert_eq!(
        provider.completions().len(),
        2,
        "asked no more than once more"
    );
    assert_eq!(
        messages.as_slice(),
        before.as_slice(),
        "the window is as it was"
    );
}

/// The summary goes out with the conversation's thinking, and only a rejection of a thinking
/// block's signature, which Claude answers wherever it enforces its check since the summary
/// has its own system prompt and no tools, sends it again without.
#[tokio::test]
async fn a_summary_rejected_over_a_thinking_signature_is_asked_again_without_the_thinking() {
    let provider = Arc::new(MockProvider::from_rounds(vec![
        vec![MockEvent::FailInvalidRequest {
            message: meka_base::error::THINKING_BINDING_REJECTION_FOR_TEST.to_string(),
        }],
        vec![
            MockEvent::Text {
                text: "the summary".to_string(),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::EndTurn,
            },
        ],
    ]));
    let (agent, store) = agent_with_checkpoint(provider.clone(), false).await;
    let mut messages = Conversation::new();
    for round in 0..6 {
        messages.append(Message::user(format!("question {round}")));
        messages.append(Message {
            role: Role::Assistant,
            content: vec![
                ContentBlock::Thinking {
                    parts: vec![meka_base::conversation::ReasoningPart::reasoning(format!(
                        "reasoning {round}"
                    ))],
                    opaque: Some(meka_base::conversation::OpaqueReasoning::Signed {
                        signature: format!("sig {round}"),
                    }),
                    provider_fields: None,
                },
                ContentBlock::Text {
                    text: format!("answer {round}"),
                    provider_fields: None,
                },
            ],
            provider_fields: None,
        });
    }

    let outcome = compact(
        &agent,
        &store,
        &mut messages,
        CompactRequest::new(CompactionTrigger::Manual),
    )
    .await;
    assert_eq!(outcome.source, CompactionSource::Summarizer);
    assert!(the_summary_message(&messages).contains("the summary"));

    let sent = provider.completions();
    let carries_signed = |messages: &[Message]| {
        messages
            .iter()
            .any(|message| message.without_claude_thinking().is_some())
    };
    assert_eq!(sent.len(), 2, "the rejected summary and the one after it");
    assert!(carries_signed(&sent[0]), "sent with the thinking first");
    assert!(!carries_signed(&sent[1]), "and again without it");
}

/// A checkpoint rejected over a thinking block's signature carries on without the thinking
/// rather than falling back to the summarizer, which writes no memory: its copy is its own, so
/// the conversation is untouched.
#[tokio::test]
async fn a_checkpoint_rejected_over_a_thinking_signature_carries_on_without_the_thinking() {
    let provider = Arc::new(MockProvider::from_rounds(vec![
        vec![MockEvent::FailInvalidRequest {
            message: meka_base::error::THINKING_BINDING_REJECTION_FOR_TEST.to_string(),
        }],
        replace_round("what I was doing", None),
    ]));
    let (agent, store) = agent_with_checkpoint(provider.clone(), true).await;
    let mut messages = Conversation::new();
    for round in 0..6 {
        messages.append(Message::user(format!("question {round}")));
        messages.append(Message {
            role: Role::Assistant,
            content: vec![
                ContentBlock::Thinking {
                    parts: vec![meka_base::conversation::ReasoningPart::reasoning(format!(
                        "reasoning {round}"
                    ))],
                    opaque: Some(meka_base::conversation::OpaqueReasoning::Signed {
                        signature: format!("sig {round}"),
                    }),
                    provider_fields: None,
                },
                ContentBlock::Text {
                    text: format!("answer {round}"),
                    provider_fields: None,
                },
            ],
            provider_fields: None,
        });
    }

    let outcome = compact(
        &agent,
        &store,
        &mut messages,
        CompactRequest::new(CompactionTrigger::Manual),
    )
    .await;
    assert_eq!(outcome.source, CompactionSource::Checkpoint);
    assert!(the_summary_message(&messages).contains("what I was doing"));

    let sent = provider.completions();
    assert_eq!(sent.len(), 2, "the rejected round and the one after it");
    assert!(sent[0].iter().any(Message::carries_claude_thinking));
    assert!(!sent[1].iter().any(Message::carries_claude_thinking));
}

/// A summary rejected for another reason is not sent again without the thinking: that would
/// cost the summary the reasoning for a rejection the thinking did not earn.
#[tokio::test]
async fn a_summary_rejected_for_another_reason_keeps_its_thinking() {
    let provider = Arc::new(MockProvider::from_rounds(vec![vec![
        MockEvent::FailInvalidRequest {
            message: "API returned status 400 Bad Request: max_tokens too large".to_string(),
        },
    ]]));
    let (agent, store) = agent_with_checkpoint(provider.clone(), false).await;
    let mut messages = Conversation::new();
    messages.append(Message::user("a question"));
    messages.append(Message {
        role: Role::Assistant,
        content: vec![
            ContentBlock::Thinking {
                parts: vec![meka_base::conversation::ReasoningPart::reasoning(
                    "reasoning",
                )],
                opaque: Some(meka_base::conversation::OpaqueReasoning::Signed {
                    signature: "sig".to_string(),
                }),
                provider_fields: None,
            },
            ContentBlock::Text {
                text: "an answer".to_string(),
                provider_fields: None,
            },
        ],
        provider_fields: None,
    });
    agent.cells().session_id.set(
        store
            .create_session(None, "test-profile".to_string())
            .await
            .expect("create session"),
    );
    let error = agent
        .compact_session(
            &mut messages,
            CompactRequest::new(CompactionTrigger::Manual),
            CancellationToken::new(),
        )
        .await
        .expect_err("rejected");
    assert!(!error.rejects_thinking_signature(), "{error}");
    assert_eq!(provider.completions().len(), 1, "not sent again");
}

#[tokio::test]
async fn checkpoint_summary_comes_from_the_tool_call() {
    let provider = Arc::new(MockProvider::from_rounds(vec![replace_round(
        "what I was doing",
        None,
    )]));
    let (agent, store) = agent_with_checkpoint(provider, true).await;
    let mut messages = conversation();

    let outcome = compact(
        &agent,
        &store,
        &mut messages,
        CompactRequest::new(CompactionTrigger::Reactive),
    )
    .await;

    assert_eq!(outcome.source, CompactionSource::Checkpoint);
    assert!(outcome.kept_recent);
    assert!(
        messages.len() > 1,
        "a tail should survive when keep_recent is left unset"
    );
    // The tail is written as copies the model reads after the boundary. This conversation
    // was never saved, so no row holds what they hold, and history says them as the only
    // record there is.
    let session = agent.cells().session_id.get().expect("a session");
    assert_eq!(
        store.load_view_events(session).await.expect("view").len(),
        messages.len()
    );
    assert_eq!(
        store.load_history(session).await.expect("history").len(),
        messages.len(),
        "the boundary and the copies"
    );
    assert!(
        messages.as_slice()[0]
            .wire_text()
            .contains("what I was doing"),
        "summary should be the tool argument, got {:?}",
        messages.as_slice()[0].wire_text()
    );
}

/// A checkpoint that ends on prose instead of a `context_replace` call is not trusted to have
/// written a summary: the prose was an answer to the conversation as often as a summary when
/// this was measured, and nothing can tell the two apart. The summarizer writes it instead.
#[tokio::test]
async fn a_checkpoint_that_never_submits_falls_back_to_the_summarizer() {
    let provider = Arc::new(MockProvider::from_rounds(vec![
        text_round("here is the state of things"),
        text_round("the summarizer's account"),
    ]));
    let (agent, store) = agent_with_checkpoint(provider, true).await;
    let mut messages = conversation();

    let outcome = compact(
        &agent,
        &store,
        &mut messages,
        CompactRequest::new(CompactionTrigger::Reactive),
    )
    .await;

    assert_eq!(outcome.source, CompactionSource::Summarizer);
    let summary = messages.as_slice()[0].wire_text();
    assert!(summary.contains("the summarizer's account"), "{summary}");
    assert!(
        !summary.contains("here is the state of things"),
        "{summary}"
    );
}

/// A checkpoint that produces neither a call nor text must not lose the conversation; the
/// standalone summarizer takes the next round.
#[tokio::test]
async fn checkpoint_producing_nothing_falls_back_to_the_summarizer() {
    let provider = Arc::new(MockProvider::from_rounds(vec![
        vec![MockEvent::MessageEnd {
            stop_reason: MockStopReason::EndTurn,
        }],
        text_round("summarized separately"),
    ]));
    let (agent, store) = agent_with_checkpoint(provider, true).await;
    let mut messages = conversation();

    let outcome = compact(
        &agent,
        &store,
        &mut messages,
        CompactRequest::new(CompactionTrigger::Reactive),
    )
    .await;

    assert_eq!(outcome.source, CompactionSource::Summarizer);
    assert!(
        messages.as_slice()[0]
            .wire_text()
            .contains("summarized separately")
    );
}

/// The emergency path runs after the provider rejected the request for being too large. A
/// checkpoint turn re-sends that same conversation, so it would be rejected identically; the
/// degraded summarizer is the only call that can still get through.
#[tokio::test]
async fn emergency_skips_the_checkpoint_even_when_it_is_enabled() {
    let provider = Arc::new(MockProvider::from_rounds(vec![text_round(
        "emergency summary",
    )]));
    let (agent, store) = agent_with_checkpoint(provider, true).await;
    let mut messages = conversation();

    let outcome = compact(
        &agent,
        &store,
        &mut messages,
        CompactRequest::new(CompactionTrigger::Emergency),
    )
    .await;

    assert_eq!(outcome.source, CompactionSource::Summarizer);
}

#[tokio::test]
async fn disabled_checkpoint_uses_the_summarizer_on_every_origin() {
    for origin in [
        CompactionTrigger::Reactive,
        CompactionTrigger::Proactive,
        CompactionTrigger::Manual,
        CompactionTrigger::Requested,
        CompactionTrigger::Retention,
    ] {
        let provider = Arc::new(MockProvider::from_rounds(vec![text_round("plain summary")]));
        let (agent, store) = agent_with_checkpoint(provider, false).await;
        let mut messages = conversation();

        let outcome = compact(&agent, &store, &mut messages, CompactRequest::new(origin)).await;

        assert_eq!(outcome.source, CompactionSource::Summarizer, "{origin:?}");
    }
}

/// Turning the page: the summary is all that is left, with no verbatim tail behind it.
#[tokio::test]
async fn keep_recent_false_leaves_only_the_summary() {
    let provider = Arc::new(MockProvider::from_rounds(vec![replace_round(
        "the whole day",
        Some(false),
    )]));
    let (agent, store) = agent_with_checkpoint(provider, true).await;
    let mut messages = conversation();

    let outcome = compact(
        &agent,
        &store,
        &mut messages,
        CompactRequest::new(CompactionTrigger::Requested),
    )
    .await;

    assert!(!outcome.kept_recent);
    assert_eq!(messages.len(), 1, "only the summary should remain");
}

/// A retention compaction keeps nothing verbatim whatever the checkpoint answers, and quotes
/// no received message, where the same answer on any other origin keeps both.
#[tokio::test]
async fn a_retention_compaction_keeps_no_tail_and_no_quotes_whatever_the_checkpoint_says() {
    let mut outcomes = Vec::new();
    for origin in [CompactionTrigger::Retention, CompactionTrigger::Requested] {
        let provider = Arc::new(MockProvider::from_rounds(vec![replace_round(
            "the whole day",
            Some(true),
        )]));
        let (agent, store) = agent_with_checkpoint(provider, true).await;
        let mut messages = conversation();
        let outcome = compact(&agent, &store, &mut messages, CompactRequest {
            trigger: origin,
            instructions: None,
            keep_recent: Some(true),
            request_in_flight: None,
        })
        .await;
        assert_eq!(outcome.source, CompactionSource::Checkpoint, "{origin:?}");
        let summary = messages.as_slice()[0].wire_text();
        outcomes.push((
            outcome.kept_recent,
            messages.len(),
            summary.contains("[Messages received"),
        ));
    }
    let [retention, requested] = outcomes[..] else {
        unreachable!("two origins");
    };
    assert_eq!(
        retention,
        (false, 1, false),
        "summary alone, nothing quoted"
    );
    assert!(
        requested.0 && requested.1 > 1 && requested.2,
        "{requested:?}"
    );
}

/// The first request after a compaction says what set it going, and only that one: Claude
/// Code clears its flag as it reads it.
#[tokio::test]
async fn the_request_after_a_compaction_reports_it_once() {
    let provider = Arc::new(MockProvider::from_rounds(vec![replace_round(
        "summary", None,
    )]));
    let (agent, store) = agent_with_checkpoint(provider, true).await;
    let mut messages = conversation();
    assert_eq!(agent.take_context_compacted(), None);

    compact(&agent, &store, &mut messages, CompactRequest {
        trigger: CompactionTrigger::Proactive,
        instructions: None,
        keep_recent: None,
        request_in_flight: None,
    })
    .await;

    assert_eq!(
        agent.take_context_compacted(),
        Some(meka_provider::CompactionKind::Auto)
    );
    assert_eq!(agent.take_context_compacted(), None);
}

/// A compaction arms the response the main thread last received for the main requests after
/// it, a second compaction before any response opens carries the same one, and the turn's
/// request after them names it, as Claude Code arms its own.
#[tokio::test]
async fn a_compaction_arms_the_response_before_it_for_the_main_requests_after() {
    let provider = Arc::new(MockProvider::from_rounds(vec![
        replace_round("first", None),
        replace_round("second", None),
        text_round("after"),
    ]));
    let (agent, store) = agent_with_checkpoint(provider.clone(), true).await;
    let before = meka_provider::MainResponse::for_test(
        Some("msg_01before".to_string()),
        Some(meka_base::stats::TurnPosition {
            prompt_index: 2,
            turn_index: 2,
        }),
    );
    *meka_base::sync::lock(&agent.main_thread.last) = Some(before.clone());
    let armed = || meka_base::sync::lock(&agent.main_thread.before_compaction).clone();
    let mut messages = conversation();
    compact(
        &agent,
        &store,
        &mut messages,
        CompactRequest::new(CompactionTrigger::Manual),
    )
    .await;
    assert_eq!(armed(), Some(before.clone()));
    assert_eq!(
        *meka_base::sync::lock(&agent.main_thread.last),
        None,
        "taken"
    );

    for message in conversation().as_slice() {
        messages.append(message.clone());
    }
    agent
        .compact_session(
            &mut messages,
            CompactRequest::new(CompactionTrigger::Manual),
            CancellationToken::new(),
        )
        .await
        .expect("a second compaction");
    assert_eq!(
        armed(),
        Some(before.clone()),
        "no response came between the two"
    );

    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("after".into(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the turn runs");
    let last = provider.streams().pop().expect("the turn's request");
    assert_eq!(last.response_before_compaction, Some(before));
}

/// The checkpoint handing back its summary is the compaction's own output, not a tool the
/// session called, so the session's list does not gain `context_replace`.
#[tokio::test]
async fn a_checkpoint_s_submission_is_not_a_tool_the_session_called() {
    let provider = Arc::new(MockProvider::from_rounds(vec![replace_round(
        "summary", None,
    )]));
    let (agent, store) = agent_with_checkpoint(provider, true).await;
    let mut messages = conversation();
    let record = compact(
        &agent,
        &store,
        &mut messages,
        CompactRequest::new(CompactionTrigger::Manual),
    )
    .await;
    assert!(!record.checkpoint.is_empty(), "the checkpoint ran");
    assert!(
        agent.session_stats_snapshot().tools_used.is_empty(),
        "{:?}",
        agent.session_stats_snapshot().tools_used
    );
}

/// A compaction a person asks for keeps nothing verbatim unless they ask for a tail, whatever
/// the checkpoint answers and whether one runs: they are starting the next stretch from the
/// summary, which is what lets a switch to another provider send it nothing of the old one.
/// Its record keeps their answer, which decides whether keeping none is a departure.
#[tokio::test]
async fn a_compaction_a_person_asks_for_keeps_a_tail_only_when_asked() {
    let summarized = || {
        vec![
            MockEvent::Text {
                text: "summary".to_string(),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::EndTurn,
            },
        ]
    };
    for (checkpoint, asked, kept) in [
        (true, None, false),
        (false, None, false),
        (true, Some(true), true),
    ] {
        let round = if checkpoint {
            replace_round("summary", Some(true))
        } else {
            summarized()
        };
        let provider = Arc::new(MockProvider::from_rounds(vec![round]));
        let (agent, store) = agent_with_checkpoint(provider, checkpoint).await;
        let mut messages = conversation();
        let outcome = compact(&agent, &store, &mut messages, CompactRequest {
            keep_recent: asked,
            ..CompactRequest::new(CompactionTrigger::Manual)
        })
        .await;
        assert_eq!(
            outcome.kept_recent, kept,
            "checkpoint {checkpoint}, asked {asked:?}"
        );
        assert_eq!(
            outcome.person_keeps_recent,
            Some(asked.unwrap_or(false)),
            "checkpoint {checkpoint}, asked {asked:?}"
        );
    }
}

/// A person's compaction after a turn that failed keeps nothing verbatim, the prompt that went
/// unanswered included: whoever writes the summary reads that prompt with the rest, and the
/// summary alone is what the next request carries.
#[tokio::test]
async fn a_compaction_a_person_asks_for_keeps_not_even_an_unanswered_prompt() {
    for checkpoint in [true, false] {
        let round = if checkpoint {
            replace_round("summary", Some(true))
        } else {
            text_round("summary")
        };
        let provider = Arc::new(MockProvider::from_rounds(vec![round]));
        let (agent, store) = agent_with_checkpoint(provider.clone(), checkpoint).await;
        let mut messages = conversation();
        messages.append(Message::user("the request that failed"));
        let outcome = compact(
            &agent,
            &store,
            &mut messages,
            CompactRequest::new(CompactionTrigger::Manual),
        )
        .await;
        assert!(!outcome.kept_recent, "checkpoint {checkpoint}");
        assert_eq!(messages.len(), 1, "checkpoint {checkpoint}");
        assert!(
            matches!(messages.as_slice()[0].content.as_slice(), [
                ContentBlock::Summary { .. }
            ]),
            "checkpoint {checkpoint}: {:?}",
            messages.as_slice()
        );
        let read: Vec<Message> = provider
            .streams()
            .into_iter()
            .flat_map(|request| request.messages)
            .chain(provider.completions().into_iter().flatten())
            .collect();
        assert!(
            read.iter()
                .any(|message| message.text_content().contains("the request that failed")),
            "checkpoint {checkpoint}: the summary covers the unanswered prompt: {read:?}"
        );
    }
}

/// The previous message and request ids name a response the request still carries.
/// Summarizing it away clears both, the way a first request has neither; a kept tail keeps
/// both.
#[tokio::test]
async fn a_compaction_that_summarizes_the_last_reply_forgets_its_ids() {
    for keep_recent in [false, true] {
        let provider = Arc::new(MockProvider::from_rounds(vec![replace_round(
            "summary",
            Some(keep_recent),
        )]));
        let (agent, store) = agent_with_checkpoint(provider, true).await;
        *meka_base::sync::lock(&agent.previous_message) = Some("msg_01last".to_string());
        *meka_base::sync::lock(&agent.previous_request) = Some("req_011last".to_string());
        let mut messages = conversation();

        let outcome = compact(&agent, &store, &mut messages, CompactRequest {
            trigger: CompactionTrigger::Requested,
            instructions: None,
            keep_recent: None,
            request_in_flight: None,
        })
        .await;

        assert_eq!(outcome.kept_recent, keep_recent);
        let expected = |id: &str| keep_recent.then(|| id.to_string());
        assert_eq!(
            *meka_base::sync::lock(&agent.previous_message),
            expected("msg_01last"),
            "keep_recent {keep_recent}"
        );
        assert_eq!(
            *meka_base::sync::lock(&agent.previous_request),
            expected("req_011last"),
            "keep_recent {keep_recent}"
        );
    }
}

/// A compaction's requests name the conversation's previous request and response, as a
/// turn's do, through copies: what answers them moves neither of the conversation's slots.
#[tokio::test]
async fn a_compaction_s_requests_name_the_conversation_s_ids_without_moving_them() {
    let provider = Arc::new(MockProvider::from_rounds(vec![]));
    let (agent, _store) = agent_with_checkpoint(provider, true).await;
    *meka_base::sync::lock(&agent.previous_message) = Some("msg_01last".to_string());
    *meka_base::sync::lock(&agent.previous_request) = Some("req_011last".to_string());

    let attribution = agent.compaction_attribution(&CompactRequest::new(CompactionTrigger::Manual));
    assert_eq!(attribution.request_class_for_test(), Some("compaction"));
    assert!(
        attribution.is_conversation_turn_for_test(),
        "the compaction reports `diagnostics`"
    );
    assert_eq!(
        attribution.previous_message_id_for_test().as_deref(),
        Some("msg_01last")
    );
    assert_eq!(
        attribution.previous_request_id_for_test().as_deref(),
        Some("req_011last")
    );

    attribution.record_request_id_for_test("req_011compaction");
    meka_provider::testing::record_message_id_for_test(
        attribution.previous_message.as_ref().expect("a copy"),
        "msg_01compaction",
    );
    assert_eq!(
        attribution.previous_request_id_for_test().as_deref(),
        Some("req_011compaction"),
        "the copy took the compaction's own answer"
    );
    assert_eq!(
        attribution.previous_message_id_for_test().as_deref(),
        Some("msg_01compaction")
    );
    assert_eq!(
        meka_base::sync::lock(&agent.previous_request).as_deref(),
        Some("req_011last"),
        "the conversation's request slot is untouched"
    );
    assert_eq!(
        meka_base::sync::lock(&agent.previous_message).as_deref(),
        Some("msg_01last"),
        "the conversation's message slot is untouched"
    );
}

/// A compaction's requests name the session of their conversation, as its turns' do, so the
/// Claude subscription sees them as part of that session.
#[tokio::test]
async fn a_compaction_s_requests_name_the_session_of_their_conversation() {
    let provider = Arc::new(MockProvider::from_rounds(vec![]));
    let (agent, store) = agent_with_checkpoint(provider, true).await;
    let session = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create session");
    agent.cells().session_id.set(session);

    let attribution = agent.compaction_attribution(&CompactRequest::new(CompactionTrigger::Manual));
    assert_eq!(attribution.root_session_id, Some(session));
}

/// `context_replace` knows more than the caller did, because it ran after reading the
/// conversation, so its answer wins over the request's.
#[tokio::test]
async fn the_tools_tail_decision_overrides_the_requests() {
    let provider = Arc::new(MockProvider::from_rounds(vec![replace_round(
        "still need the recent turns",
        Some(true),
    )]));
    let (agent, store) = agent_with_checkpoint(provider, true).await;
    let mut messages = conversation();

    let outcome = compact(&agent, &store, &mut messages, CompactRequest {
        trigger: CompactionTrigger::Requested,
        instructions: None,
        keep_recent: Some(false),
        request_in_flight: None,
    })
    .await;

    assert!(outcome.kept_recent);
    assert!(messages.len() > 1);
}

/// The proactive trigger fires *after* this turn's user message is appended, so a
/// checkpoint that blindly pushed its instruction would send two consecutive user turns.
/// Anthropic rejects that, and `compact_session` swallows the error into the summarizer
/// fallback, so the damage would be a permanently-degraded trigger and one warn line.
#[tokio::test]
async fn the_checkpoint_instruction_never_creates_two_user_turns() {
    let recorded = Arc::new(MockProvider::from_rounds(vec![replace_round("ok", None)]));
    let (agent, store) =
        agent_with_checkpoint(Arc::clone(&recorded) as Arc<dyn Provider>, true).await;
    let mut messages = conversation();
    // Exactly the shape the proactive path compacts in: a user message on the end.
    messages.append(Message::user("the request that pushed us over"));

    compact(
        &agent,
        &store,
        &mut messages,
        CompactRequest::new(CompactionTrigger::Proactive),
    )
    .await;

    // What the provider was actually handed, not a local reconstruction of it: an
    // assertion built from the test's own arithmetic passes just as happily when the
    // production path pushes a message of its own.
    let sent = recorded.completions();
    let sent = sent.first().expect("the checkpoint made a call");
    for pair in sent.windows(2) {
        assert!(
            !(pair[0].role == Role::User && pair[1].role == Role::User),
            "two consecutive user messages would be rejected by the provider"
        );
    }
    let last = sent.last().expect("non-empty");
    assert!(
        last.text_content().contains("Checkpoint"),
        "the instruction must be the last thing the model reads"
    );
    assert!(
        last.text_content()
            .contains("the request that pushed us over"),
        "merging must not drop the message it merged into"
    );
}

/// `keep_recent: false` is a bet that the checkpoint saved what mattered. When the
/// checkpoint never ran, the bet was never placed, so discarding the tail on top of a
/// truncated summary would turn one failure into permanent data loss.
#[tokio::test]
async fn a_failed_checkpoint_does_not_honor_keep_recent_false() {
    let provider = Arc::new(MockProvider::from_rounds(vec![
        vec![MockEvent::Fail {
            message: "checkpoint call failed".to_string(),
        }],
        text_round("fallback summary"),
    ]));
    let (agent, store) = agent_with_checkpoint(provider, true).await;
    let mut messages = conversation();

    let outcome = compact(&agent, &store, &mut messages, CompactRequest {
        trigger: CompactionTrigger::Requested,
        instructions: None,
        keep_recent: Some(false),
        request_in_flight: None,
    })
    .await;

    assert_eq!(outcome.source, CompactionSource::Summarizer);
    assert!(
        outcome.kept_recent,
        "a failed checkpoint must not also cost the verbatim tail"
    );
    assert!(messages.len() > 1);
}

/// The checkpoint runs when the window is nearly full, so an unbounded tool result would
/// overflow the very request that is supposed to shrink it. A normal turn spills oversized
/// results to the scratchpad; the checkpoint loop is not a turn, so it truncates instead.
#[test]
fn checkpoint_tool_results_are_bounded_like_a_normal_turn() {
    use meka_base::conversation::ToolResultContent;

    let limit = meka_base::conversation::MAX_INLINE_RESULT_BYTES;
    let bounded = bound_checkpoint_result(vec![ToolResultContent::Text {
        text: "x".repeat(limit * 3),
    }]);
    let ToolResultContent::Text { text } = &bounded[0] else {
        panic!("text in, text out");
    };
    assert!(text.len() < limit * 2, "still {} bytes", text.len());
    assert!(
        text.contains("truncated"),
        "the cut has to be visible to the model"
    );

    // Anything already within the limit is passed through untouched, so the common case
    // costs nothing and reads exactly as the tool wrote it.
    let small = bound_checkpoint_result(vec![ToolResultContent::Text {
        text: "short".to_string(),
    }]);
    let ToolResultContent::Text { text } = &small[0] else {
        panic!("text in, text out");
    };
    assert_eq!(text, "short");
}

/// A compaction must not inflate the turn count `/status` reports: it is work Meka did on
/// its own, not a turn the user asked for. The matching "the tokens *are* billed" half
/// lives in `meka_base::stats`, which can observe a non-zero usage the mock cannot produce.
#[tokio::test]
async fn compaction_is_not_counted_as_a_turn() {
    let provider = Arc::new(MockProvider::from_rounds(vec![replace_round("done", None)]));
    let (agent, store) = agent_with_checkpoint(provider, true).await;
    let mut messages = conversation();

    let before = agent.session_stats.snapshot();
    compact(
        &agent,
        &store,
        &mut messages,
        CompactRequest::new(CompactionTrigger::Manual),
    )
    .await;
    let after = agent.session_stats.snapshot();

    assert_eq!(
        after.turns, before.turns,
        "a compaction is not a turn the user asked for"
    );
    // The token half is asserted in `meka_base::stats`: `MockProvider` reports
    // `TokenUsage::default()`, so there is nothing here for a total to grow by.
}

/// The proactive trigger fires after this turn's user message is appended and before the
/// first request is sent, so a `keep_recent: false` there would delete the request the model
/// is about to answer, and it would answer the summary instead.
#[tokio::test]
async fn a_trailing_unanswered_request_is_never_discarded() {
    let provider = Arc::new(MockProvider::from_rounds(vec![replace_round(
        "everything is covered",
        Some(false),
    )]));
    let (agent, store) = agent_with_checkpoint(provider, true).await;
    let mut messages = conversation();
    messages.append(Message::user("refactor this to async"));

    let outcome = compact(
        &agent,
        &store,
        &mut messages,
        CompactRequest::new(CompactionTrigger::Proactive),
    )
    .await;

    assert!(outcome.kept_recent, "the pending request must survive");
    let survived = messages
        .as_slice()
        .iter()
        .any(|message| message.text_content().contains("refactor this to async"));
    assert!(survived, "the user's unanswered request was compacted away");
}

/// A checkpoint that never called `context_replace` cannot have judged whether the tail is
/// covered, so a `context_compact(keep_recent: false)` is not honored on its account: the
/// summarizer's summary works from an excerpt, and discarding the tail on its strength would
/// compound a fallback into data loss.
#[tokio::test]
async fn a_checkpoint_that_never_submits_keeps_the_tail_even_when_the_caller_asked_not_to() {
    let provider = Arc::new(MockProvider::from_rounds(vec![
        text_round("now let me save the last one"),
        text_round("the summarizer's account"),
    ]));
    let (agent, store) = agent_with_checkpoint(provider, true).await;
    let mut messages = conversation();

    let outcome = compact(&agent, &store, &mut messages, CompactRequest {
        trigger: CompactionTrigger::Requested,
        instructions: None,
        keep_recent: Some(false),
        request_in_flight: None,
    })
    .await;

    assert_eq!(outcome.source, CompactionSource::Summarizer);
    assert!(
        outcome.kept_recent,
        "a stray sentence must not become the whole context"
    );
    assert!(messages.len() > 1);
}

// What compaction copies as it was written, and what it leaves to the summary.

/// The newest that fit the budget, oldest first when read.
#[test]
fn retained_messages_are_the_newest_that_fit_returned_oldest_first() {
    let head = vec![
        Message::user("first rule: stay polite"),
        Message::assistant_text("noted"),
        Message::user("second rule: answer in French"),
        Message::assistant_text("noted"),
        Message::user("third rule: no acronyms"),
        Message::assistant_text("noted"),
    ];
    // The section's own frame is paid for first, then the entries as rendered.
    let two_messages = meka_base::tokens::estimate_text(&retained_section(&[]))
        + meka_base::tokens::estimate_text("> second rule: answer in French")
        + meka_base::tokens::estimate_text("> third rule: no acronyms");

    let retained = retained_messages(&head, None, two_messages);

    assert_eq!(retained, vec![
        "> second rule: answer in French".to_string(),
        "> third rule: no acronyms".to_string(),
    ]);
}

/// The one that overflows the budget keeps its beginning and says where it was cut.
#[test]
fn the_message_that_overflows_the_budget_keeps_its_head() {
    let head = vec![
        Message::user("a".repeat(400)),
        Message::assistant_text("ok"),
        Message::user("the newest"),
    ];
    let budget = meka_base::tokens::estimate_text(&retained_section(&[]))
        + meka_base::tokens::estimate_text("> the newest")
        + 40;

    let retained = retained_messages(&head, None, budget);

    assert_eq!(retained.len(), 2, "{retained:?}");
    assert!(retained[0].starts_with("> aaaa"), "{}", retained[0]);
    assert!(
        retained[0].ends_with("> [... cut here; the archive holds all of it ...]"),
        "{}",
        retained[0]
    );
    assert!(retained[0].len() < 400, "{}", retained[0]);
    assert_eq!(retained[1], "> the newest");
}

/// Blank lines around a message are quoted as nothing, since a quote mark on an empty line
/// carries nothing, and a cut keeps what it has when it lands on one.
#[test]
fn blank_lines_around_a_message_are_not_quoted() {
    assert_eq!(quote_lines("a line\n\n\n"), "> a line");
    assert_eq!(quote_lines("\n\na line"), "> a line");
    let head = vec![Message::user(format!("\n\n{}", "b".repeat(400)))];
    let budget = meka_base::tokens::estimate_text(&retained_section(&[])) + 40;

    let retained = retained_messages(&head, None, budget);

    assert_eq!(retained.len(), 1, "{retained:?}");
    assert!(retained[0].starts_with("> bbbb"), "{}", retained[0]);
    assert!(
        retained[0].ends_with("> [... cut here; the archive holds all of it ...]"),
        "{}",
        retained[0]
    );
}

/// A first split that fell under the split's minimum summarizes everything but the trailing
/// prompt, and the cut second split can then land on a boundary whose head holds no received
/// message. An empty section costs nothing, so the first split stands and the late message is
/// still copied.
#[test]
fn the_first_split_stands_when_the_cut_one_would_copy_nothing() {
    let mut messages = Conversation::new();
    messages.append(summary_message(format!(
        "{COMPACTION_SUMMARY_PREFIX}\n\nan old summary"
    )));
    for _ in 0..3 {
        messages.append(assistant_tool_use());
        messages.append(Message {
            role: Role::User,
            content: vec![ContentBlock::ToolResult {
                tool_use_id: "call-1".to_string(),
                content: vec![meka_base::conversation::ToolResultContent::Text {
                    text: "x".repeat(6_000),
                }],
                is_error: false,
                display: None,
            }],
            provider_fields: None,
        });
    }
    messages.append(Message::user("a rule stated late"));
    messages.append(Message::assistant_text("noted"));
    messages.append(Message::user("the trailing prompt"));
    let view = messages.as_slice();
    let window = 40_000;
    let (_, cut_tail) = compute_compaction_split(view, compaction_tail_budget(window));
    assert!(
        cut_tail.len() >= 4 && cut_tail.len() < view.len() - 1,
        "the fixture must make the cut split land above the minimum: {}",
        cut_tail.len()
    );

    let (head, tail, retained) = split_and_retain(
        view,
        Kept::Recent,
        true,
        Some("the trailing prompt"),
        window,
    );

    assert_eq!(retained, vec!["> a rule stated late".to_string()]);
    assert_eq!(tail.len(), 1, "everything but the prompt is summarized");
    assert_eq!(head.len() + tail.len(), view.len());
}

/// What enters the window is the quoted rendering, two bytes more per line than the words, so
/// that is what the budget is spent on: a message of many short lines costed by its words
/// alone would be admitted whole and overrun the budget by the quoting of every line.
#[test]
fn a_message_is_costed_as_rendered() {
    let many_lines = (0..80).map(|_| "a line").collect::<Vec<_>>().join("\n");
    let head = vec![Message::user(many_lines.clone())];
    let frame = meka_base::tokens::estimate_text(&retained_section(&[]));
    let as_rendered = meka_base::tokens::estimate_text(&quote_lines(&many_lines));
    let by_words = meka_base::tokens::estimate_text(&many_lines);
    assert!(as_rendered > by_words + 20, "{as_rendered} vs {by_words}");
    // Room for the words but not for the rendering.
    let budget = frame + by_words + 10;

    let retained = retained_messages(&head, None, budget);

    assert_eq!(retained.len(), 1, "{retained:?}");
    assert!(
        retained[0].ends_with("> [... cut here; the archive holds all of it ...]"),
        "costed by its words, the message was admitted whole: {}",
        retained[0]
    );
}

/// Text Meka wrote in a user message's place was not sent by anyone, and an earlier summary's
/// quotes are not quoted again; an inbox item is kept with the header that says who sent it,
/// even when it rode a tool-result message.
#[test]
fn only_what_a_person_sent_is_retained() {
    let relayed = "[Message from alice, arrived 10:00]\nplease call me".to_string();
    let head = vec![
        summary_message(format!(
            "{COMPACTION_SUMMARY_PREFIX}\n\nolder summary\n\n{RETAINED_MESSAGES_HEADER}\n> \
                 quoted before\n{RETAINED_MESSAGES_END}"
        )),
        Message::assistant_text("continuing"),
        Message {
            role: Role::User,
            content: vec![ContentBlock::HarnessNote {
                note: "something Meka said".to_string(),
            }],
            provider_fields: None,
        },
        Message::assistant_text("ok"),
        Message::nudge_message(
            meka_base::conversation::NudgeKind::VisibleReply,
            meka_base::conversation::THINKING_ONLY_NUDGE,
        ),
        Message::assistant_text("sorry"),
        Message::user("   \n  "),
        Message::assistant_text("nothing to answer"),
        Message {
            role: Role::User,
            content: vec![
                ContentBlock::ToolResult {
                    tool_use_id: "t1".to_string(),
                    content: Vec::new(),
                    is_error: false,
                    display: None,
                },
                ContentBlock::Text {
                    text: relayed.clone(),
                    provider_fields: None,
                },
            ],
            provider_fields: None,
        },
        Message::assistant_text("will do"),
    ];

    let retained = retained_messages(&head, None, 10_000);

    assert_eq!(retained, vec![quote_lines(&relayed)]);
}

/// The request a running turn is answering is quoted by its own section, so it is not copied
/// here as well.
#[test]
fn the_request_in_flight_is_not_retained_twice() {
    let head = vec![
        Message::user("an earlier question"),
        Message::assistant_text("an answer"),
        Message::user("the request being answered"),
    ];

    let retained = retained_messages(&head, Some("the request being answered"), 10_000);

    assert_eq!(retained, vec!["> an earlier question".to_string()]);
}

/// A rule stated in a later turn that the summary left out. Whatever the
/// summary says, the rule is in the summary message as written, quoted under the header the
/// index knows, oldest first, and the directive says the quoted messages were handled.
#[tokio::test]
async fn a_rule_the_summary_left_out_is_still_in_the_summary_message_as_written() {
    let provider = Arc::new(MockProvider::from_rounds(vec![replace_round(
        "a summary that forgot the rule",
        Some(false),
    )]));
    let (agent, store) = agent_with_checkpoint(provider, true).await;
    let mut messages = conversation();
    let rule = "One more rule: the flag must be spelled --quiet with no -q short form.";
    messages.append(Message::user(rule));
    messages.append(Message::assistant_text("Noted."));

    let outcome = compact(
        &agent,
        &store,
        &mut messages,
        CompactRequest::new(CompactionTrigger::Reactive),
    )
    .await;

    assert_eq!(outcome.source, CompactionSource::Checkpoint);
    let summary = messages.as_slice()[0].wire_text();
    assert!(summary.contains(&format!("> {rule}")), "{summary}");
    assert!(
        summary.contains("The messages quoted above are there for their wording"),
        "{summary}"
    );
    let start = summary.find(RETAINED_MESSAGES_HEADER).expect("header");
    let end = summary.find(RETAINED_MESSAGES_END).expect("end");
    let section = &summary[start..end];
    let earlier = section
        .find("user 4")
        .expect("the message before the rule fits too");
    let late = section.find(rule).expect("the rule");
    assert!(earlier < late, "oldest first: {section}");
    assert!(
        !summary[end..].contains(rule),
        "quoted once, in the section: {summary}"
    );
}

/// The next compaction copies from what was said since the last one, never from the summary
/// it replaces: a summary's own quotes are not quoted again, so the section does not grow
/// with each pass.
#[tokio::test]
async fn a_summary_s_own_quotes_are_not_quoted_again() {
    let provider = Arc::new(MockProvider::from_rounds(vec![
        replace_round("first summary", Some(false)),
        replace_round("second summary", Some(false)),
    ]));
    let (agent, store) = agent_with_checkpoint(provider, true).await;
    let mut messages = conversation();
    messages.append(Message::user("a rule stated late"));
    messages.append(Message::assistant_text("noted"));
    compact(
        &agent,
        &store,
        &mut messages,
        CompactRequest::new(CompactionTrigger::Reactive),
    )
    .await;
    messages.append(Message::user("a question after the first compaction"));
    messages.append(Message::assistant_text("an answer"));

    compact(
        &agent,
        &store,
        &mut messages,
        CompactRequest::new(CompactionTrigger::Reactive),
    )
    .await;

    let summary = messages.as_slice()[0].wire_text();
    assert_eq!(
        summary.matches(RETAINED_MESSAGES_HEADER).count(),
        1,
        "{summary}"
    );
    assert!(
        summary.contains("> a question after the first compaction"),
        "{summary}"
    );
    assert!(!summary.contains("> a rule stated late"), "{summary}");
    assert!(
        !summary.contains(&format!("> {COMPACTION_SUMMARY_PREFIX}")),
        "{summary}"
    );
}

/// A worker's brief is the request in flight and a long tool loop has no message of anyone's
/// in its head, so there is nothing to copy; the tail then keeps the whole verbatim budget
/// rather than paying for an empty section.
#[test]
fn the_tail_keeps_the_whole_verbatim_budget_when_there_is_nothing_to_copy() {
    let prompt = "the brief";
    // One brief, then rounds small enough that the two budgets keep different numbers of
    // them.
    let mut messages = Conversation::new();
    messages.append(Message::user(prompt));
    for round in 0..60 {
        messages.append(assistant_tool_use());
        messages.append(Message {
            role: Role::User,
            content: vec![ContentBlock::ToolResult {
                tool_use_id: "call-1".to_string(),
                content: vec![meka_base::conversation::ToolResultContent::Text {
                    text: format!("result {round} {}", "x".repeat(300)),
                }],
                is_error: false,
                display: None,
            }],
            provider_fields: None,
        });
    }
    let view = messages.as_slice();
    let window = 40_000;

    let (head, tail, retained) = split_and_retain(view, Kept::Recent, true, Some(prompt), window);

    assert!(retained.is_empty(), "{retained:?}");
    let (_, full_tail) = compute_compaction_split(
        view,
        meka_tools::session::compaction_verbatim_budget(window),
    );
    assert_eq!(tail.len(), full_tail.len());
    let (_, cut_tail) = compute_compaction_split(view, compaction_tail_budget(window));
    assert!(tail.len() > cut_tail.len(), "the tail was cut for nothing");
    assert_eq!(head.len() + tail.len(), view.len());
}

/// When there is something to copy, its share comes out of the tail, not on top of it, so
/// what a compaction carries past the boundary stays within the verbatim budget.
#[test]
fn copying_messages_takes_its_share_from_the_tail() {
    let mut messages = conversation();
    messages.append(Message::user("a rule stated late"));
    messages.append(Message::assistant_text("noted"));
    let view = messages.as_slice();
    let window = 40_000;

    let (head, tail, retained) = split_and_retain(view, Kept::Recent, true, None, window);

    assert!(!retained.is_empty());
    let (_, cut_tail) = compute_compaction_split(view, compaction_tail_budget(window));
    assert_eq!(tail.len(), cut_tail.len());
    assert_eq!(head.len() + tail.len(), view.len());
    assert_eq!(
        compaction_retained_budget(window) + compaction_tail_budget(window),
        meka_tools::session::compaction_verbatim_budget(window)
    );
}

/// The checkpoint is the one moment the agent can save what is about to be destroyed, so it
/// has to see all of it. A request cut to the newest messages would have the agent summarize
/// a conversation whose opening brief it was never shown.
#[tokio::test]
async fn the_checkpoint_sees_the_whole_conversation() {
    let recorded = Arc::new(MockProvider::from_rounds(vec![replace_round("ok", None)]));
    let (agent, store) =
        agent_with_checkpoint(Arc::clone(&recorded) as Arc<dyn Provider>, true).await;
    let mut messages = alternating_turns(150);
    let full = messages.len();

    compact(
        &agent,
        &store,
        &mut messages,
        CompactRequest::new(CompactionTrigger::Reactive),
    )
    .await;

    let sent = recorded.completions();
    let sent = sent.first().expect("the checkpoint made a call");
    // Every message, plus the instruction as a message of its own since the conversation ends
    // on an assistant turn.
    assert_eq!(
        sent.len(),
        full + 1,
        "the checkpoint was handed a cut conversation"
    );
    assert_eq!(sent[0].text_content(), "question 0");
}

/// The seed that stands in for a measurement after a compaction has to count what the
/// measurement counts. The summary alone reads as a few percent of the window while the system
/// prompt and tool schemas still occupy what they did, and the model's next `context_check`
/// would plan against room it does not have.
#[tokio::test]
async fn the_gauge_after_a_compaction_counts_the_fixed_overhead() {
    let provider = Arc::new(MockProvider::from_rounds(vec![replace_round("ok", None)]));
    let (agent, store) = agent_with_checkpoint(provider as Arc<dyn Provider>, true).await;
    agent
        .cells()
        .context_overhead
        .store(12_000, std::sync::atomic::Ordering::Relaxed);
    let mut messages = conversation();

    compact(
        &agent,
        &store,
        &mut messages,
        CompactRequest::new(CompactionTrigger::Manual),
    )
    .await;

    let seeded = agent
        .cells()
        .context_tokens
        .load(std::sync::atomic::Ordering::Relaxed);
    let conversation_alone = meka_base::tokens::estimate_messages(messages.as_slice());
    assert_eq!(
        seeded,
        conversation_alone + 12_000,
        "the seed must carry the overhead the measurement it replaces carried"
    );
}

/// An edit changes a memory as durably as a write does, so a checkpoint's report names the
/// memories it edited with the ones it wrote, each once however many calls touched it.
#[tokio::test]
async fn a_checkpoint_reports_each_memory_it_wrote_or_edited_once() {
    let call = |id: &str, name: &str, memory: &str| {
        vec![
            MockEvent::ToolUseStart {
                id: id.to_string(),
                name: name.to_string(),
            },
            MockEvent::ToolUseEnd {
                input: serde_json::json!({"name": memory}),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::ToolUse,
            },
        ]
    };
    let provider = Arc::new(MockProvider::from_rounds(vec![
        call("call-1", "memory_write", "a"),
        call("call-2", "memory_edit", "a"),
        call("call-3", "memory_edit", "b"),
        replace_round("summary", None),
    ]));
    let registry = meka_tools::ToolRegistry::for_test(
        ["memory_write", "memory_edit"]
            .into_iter()
            .map(|name| {
                Arc::new(StubTool {
                    name: name.to_string(),
                    calls: Default::default(),
                }) as Arc<dyn meka_tools::Tool>
            })
            .collect(),
    );
    let (agent, store) = agent_with_registry_and_checkpoint(provider, registry).await;
    let mut messages = conversation();

    let outcome = compact(
        &agent,
        &store,
        &mut messages,
        CompactRequest::new(CompactionTrigger::Manual),
    )
    .await;

    assert_eq!(outcome.source, CompactionSource::Checkpoint);
    assert_eq!(outcome.memories_written, ["a", "b"]);
}

/// A checkpoint runs unattended and can call `memory_write`, which overwrites a note in
/// place, durably and instance-wide. With approvals on, a call above the level is a
/// question for the user, and the checkpoint has to ask it the way dispatch does rather
/// than run the write because nobody was watching. At `none` every tool is above the
/// level, so every checkpoint write is a question.
#[tokio::test]
async fn approvals_are_honored_inside_the_checkpoint() {
    use meka_base::ports::{PermissionOutcome, testing::Recorder};

    let provider = Arc::new(MockProvider::from_rounds(vec![
        vec![
            MockEvent::ToolUseStart {
                id: "call-1".to_string(),
                name: "memory_write".to_string(),
            },
            MockEvent::ToolUseEnd {
                input: serde_json::json!({"name": "note", "description": "d"}),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::ToolUse,
            },
        ],
        replace_round("summary after a refusal", None),
    ]));
    let recorder = Arc::new(Recorder::with_permission(PermissionOutcome::Deny));
    // A registry that actually holds `memory_write`, so the call resolves and reaches the
    // gate. Against an empty registry it would fall through to "not available during a
    // checkpoint" and the test would assert nothing.
    let registry = meka_tools::ToolRegistry::for_test(vec![Arc::new(StubTool {
        name: "memory_write".to_string(),
        calls: Default::default(),
    })]);
    let (mut agent, store) = agent_with_registry_and_checkpoint(provider, registry).await;
    agent.cells.record_for_test(&recorder);
    agent.cells.permission = SharedPermission::new(
        meka_base::permission::Permission::None,
        meka_base::permission::EnabledPermissions::ALL,
    )
    .with_approvals(true);
    let mut messages = conversation();

    let outcome = compact(
        &agent,
        &store,
        &mut messages,
        CompactRequest::new(CompactionTrigger::Manual),
    )
    .await;

    // The denial is a tool error, not a dead end: the checkpoint carries on and still
    // submits, so a refused write costs a note rather than the whole summary.
    assert_eq!(outcome.source, CompactionSource::Checkpoint);
    assert_eq!(
        recorder.permission_requests(),
        vec!["memory_write".to_string()],
        "the write must be gated, and `context_replace` must not be"
    );
    assert!(
        outcome.memories_written.is_empty(),
        "a denied write must not be reported as written"
    );
}

/// The permission is read at each tool call, not once when the checkpoint began. A user
/// who drops the level during the checkpoint means the next call, and a snapshot taken
/// eight round trips earlier would let `memory_write` run at `none`.
#[tokio::test]
async fn the_checkpoint_reads_the_permission_at_each_call() {
    let calls: Arc<std::sync::Mutex<Vec<SeenCall>>> = Default::default();
    let provider = Arc::new(MockProvider::from_rounds(vec![
        vec![
            // Long enough for the level to drop while the round is in flight.
            MockEvent::Sleep { ms: 80 },
            MockEvent::ToolUseStart {
                id: "call-1".to_string(),
                name: "memory_write".to_string(),
            },
            MockEvent::ToolUseEnd {
                input: serde_json::json!({"name": "note", "description": "d"}),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::ToolUse,
            },
        ],
        replace_round("summary after a refusal", None),
    ]));
    let registry = meka_tools::ToolRegistry::for_test(vec![Arc::new(StubTool {
        name: "memory_write".to_string(),
        calls: Arc::clone(&calls),
    })]);
    let (mut agent, store) = agent_with_registry_and_checkpoint(provider, registry).await;
    agent.cells.permission = SharedPermission::new(
        meka_base::permission::Permission::Read,
        meka_base::permission::EnabledPermissions::ALL,
    );
    let permission = agent.cells.permission.clone();
    let mut messages = conversation();

    let (outcome, ()) = tokio::join!(
        compact(
            &agent,
            &store,
            &mut messages,
            CompactRequest::new(CompactionTrigger::Manual),
        ),
        async {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            permission.set_unchecked(meka_base::permission::Permission::None);
        }
    );

    assert_eq!(outcome.source, CompactionSource::Checkpoint);
    assert!(
        calls.lock().expect("calls").is_empty(),
        "a call admitted at `read` must not run once the level is `none`"
    );
}

/// The checkpoint door applies the rule dispatch does: a call the level alone refuses is not
/// put to the user, whose yes could not matter, and the checkpoint carries on with the refusal
/// as that call's result.
#[tokio::test]
async fn a_checkpoint_call_the_level_alone_refuses_is_not_asked_about() {
    use meka_base::ports::{PermissionOutcome, testing::Recorder};

    struct RefusedAtLevel;

    #[async_trait::async_trait]
    impl meka_tools::Tool for RefusedAtLevel {
        fn definition(&self) -> ToolDefinition {
            ToolDefinition {
                name: "memory_write".to_string(),
                description: "fixture".to_string(),
                parameters: serde_json::json!({"type": "object", "properties": {}}),
                ..Default::default()
            }
        }

        fn required_permission(&self) -> meka_base::permission::Permission {
            meka_base::permission::Permission::Workspace
        }

        async fn refusal_at_level(
            &self,
            level: meka_base::permission::Permission,
            _input: &serde_json::Value,
        ) -> Option<meka_tools::ToolOutput> {
            (level != meka_base::permission::Permission::Unrestricted)
                .then(|| meka_tools::ToolOutput::text("refused at this level".to_string(), true))
        }

        async fn execute(
            &self,
            _input: serde_json::Value,
            _context: meka_tools::ToolContext,
        ) -> Result<meka_tools::ToolOutput> {
            panic!("a call refused at the level must not run");
        }
    }

    let provider = Arc::new(MockProvider::from_rounds(vec![
        vec![
            MockEvent::ToolUseStart {
                id: "call-1".to_string(),
                name: "memory_write".to_string(),
            },
            MockEvent::ToolUseEnd {
                input: serde_json::json!({"name": "note"}),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::ToolUse,
            },
        ],
        replace_round("summary after a refusal", None),
    ]));
    // Would allow, so a prompt that reached it would run the tool and hit the panic above.
    let recorder = Arc::new(Recorder::with_permission(PermissionOutcome::Allow));
    let registry = meka_tools::ToolRegistry::for_test(vec![Arc::new(RefusedAtLevel)]);
    let (mut agent, store) = agent_with_registry_and_checkpoint(provider, registry).await;
    agent.cells.record_for_test(&recorder);
    agent.cells.permission = SharedPermission::new(
        meka_base::permission::Permission::Read,
        meka_base::permission::EnabledPermissions::ALL,
    )
    .with_approvals(true);
    let mut messages = conversation();

    let outcome = compact(
        &agent,
        &store,
        &mut messages,
        CompactRequest::new(CompactionTrigger::Manual),
    )
    .await;

    assert_eq!(outcome.source, CompactionSource::Checkpoint);
    assert!(
        recorder.permission_requests().is_empty(),
        "nobody is asked about a call the level refuses anyway: {:?}",
        recorder.permission_requests()
    );
}

/// Each checkpoint call is told as it finishes, under the compaction's id and its place, ahead
/// of the compaction's own end: what it wrote stays written whether or not the compaction
/// lands, as here, where the summarizer the checkpoint fell back to fails.
#[tokio::test]
async fn a_checkpoint_tells_each_call_as_it_finishes() {
    let provider = Arc::new(MockProvider::from_rounds(vec![
        vec![
            MockEvent::ToolUseStart {
                id: "call-1".to_string(),
                name: "memory_write".to_string(),
            },
            MockEvent::ToolUseEnd {
                input: serde_json::json!({"name": "note"}),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::ToolUse,
            },
        ],
        text_round("noted"),
        vec![MockEvent::Fail {
            message: "the summarizer failed".to_string(),
        }],
    ]));
    let registry = meka_tools::ToolRegistry::for_test(vec![Arc::new(StubTool {
        name: "memory_write".to_string(),
        calls: Arc::new(std::sync::Mutex::new(Vec::new())),
    })]);
    let (mut agent, store) = agent_with_registry_and_checkpoint(provider, registry).await;
    let recorder = Arc::new(meka_base::ports::testing::Recorder::new());
    agent.cells.record_for_test(&recorder);
    let mut messages = conversation();
    agent.cells().session_id.set(
        store
            .create_session(None, "test-profile".to_string())
            .await
            .expect("create session"),
    );

    let result = agent
        .compact_session(
            &mut messages,
            CompactRequest::new(CompactionTrigger::Requested),
            CancellationToken::new(),
        )
        .await;
    assert!(result.is_err(), "{result:?}");

    let events = recorder.events();
    let compaction = events
        .iter()
        .find_map(|event| match event {
            EngineEvent::CompactionStarted { id, .. } => Some(id.clone()),
            _ => None,
        })
        .expect("the compaction opens");
    let told = events
        .iter()
        .position(|event| {
            matches!(event, EngineEvent::CheckpointCallCompleted { id, name, is_error, .. }
                if *id == meka_base::ports::checkpoint_call_id(&compaction, 1)
                    && name == "memory_write"
                    && !is_error)
        })
        .unwrap_or_else(|| panic!("the write is told: {events:?}"));
    let failed = events
        .iter()
        .position(|event| matches!(event, EngineEvent::CompactionFailed { .. }))
        .expect("the failure is announced");
    assert!(
        told < failed,
        "as it finishes, not when the compaction ends: {events:?}"
    );
}

/// The checkpoint is the longest thing compaction does, and with approvals on it can block
/// on a human. A bare token with no signal source would make Ctrl+C a no-op.
#[tokio::test]
async fn an_interrupt_ends_the_checkpoint_and_falls_back() {
    let provider = Arc::new(MockProvider::from_rounds(vec![text_round("fallback")]));
    let (agent, store) = agent_with_checkpoint(provider, true).await;
    let mut messages = conversation();
    agent.cells().session_id.set(
        store
            .create_session(None, "test-profile".to_string())
            .await
            .expect("create session"),
    );

    let cancellation = CancellationToken::new();
    cancellation.cancel();
    let outcome = agent
        .compact_session(
            &mut messages,
            CompactRequest::new(CompactionTrigger::Manual),
            cancellation,
        )
        .await
        .expect("compaction still completes");

    // Interrupting the checkpoint must not fail the compaction: the user asked for the
    // checkpoint to stop, not for the window to stay full.
    assert_eq!(outcome.source, CompactionSource::Summarizer);
}

/// A stop that lands while the checkpoint's reply is still being generated drops that reply
/// rather than waiting it out, and the summarizer then does the job, as it does for a stop
/// that lands between rounds. The mock's slept reply stands in for one still being generated.
#[tokio::test]
async fn an_interrupt_drops_a_checkpoint_reply_still_being_generated() {
    let provider = Arc::new(MockProvider::from_rounds(vec![
        vec![
            MockEvent::Sleep { ms: 3000 },
            MockEvent::Text {
                text: "never delivered".to_string(),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::EndTurn,
            },
        ],
        text_round("fallback"),
    ]));
    let (agent, store) = agent_with_checkpoint(provider, true).await;
    let mut messages = conversation();
    agent.cells().session_id.set(
        store
            .create_session(None, "test-profile".to_string())
            .await
            .expect("create session"),
    );

    let cancellation = crate::TurnCancellation::new();
    let stop = tokio::spawn({
        let cancellation = cancellation.clone();
        async move {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            cancellation.cancel(meka_base::turn::CancelReason::Client);
        }
    });
    let started = std::time::Instant::now();
    let outcome = agent
        .compact_session(
            &mut messages,
            CompactRequest::new(CompactionTrigger::Manual),
            cancellation.token().clone(),
        )
        .await
        .expect("compaction still completes");
    stop.await.expect("the stop landed");
    assert_eq!(outcome.source, CompactionSource::Summarizer);
    assert!(
        started.elapsed() < std::time::Duration::from_secs(2),
        "the stop must drop the checkpoint's reply, not wait for it: {:?}",
        started.elapsed()
    );
}

/// A stop during the summarizer's call of a compaction a person asked for does not cut it:
/// the summary is what they asked for, so the call runs to its answer and the window shrinks.
/// The reply is held on a gate the test opens only once the compaction has been polled after
/// the stop, so a call the stop cut would have ended by then.
#[tokio::test]
async fn a_stop_during_the_summary_of_a_compaction_a_person_asked_for_does_not_cut_it() {
    let gate = CancellationToken::new();
    let provider = Arc::new(MockProvider::from_rounds(vec![vec![
        MockEvent::Hold { gate: gate.clone() },
        MockEvent::Text {
            text: "the summary".to_string(),
        },
        MockEvent::MessageEnd {
            stop_reason: MockStopReason::EndTurn,
        },
    ]]));
    let (agent, store) =
        agent_with_checkpoint(Arc::clone(&provider) as Arc<dyn Provider>, false).await;
    agent.cells().session_id.set(
        store
            .create_session(None, "test-profile".to_string())
            .await
            .expect("create session"),
    );
    let mut messages = conversation();
    let cancellation = CancellationToken::new();
    let stop = async {
        while provider.completions().is_empty() {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        cancellation.cancel();
        for _ in 0..4 {
            tokio::task::yield_now().await;
        }
        gate.cancel();
    };
    let (outcome, ()) = tokio::join!(
        agent.compact_session(
            &mut messages,
            CompactRequest::new(CompactionTrigger::Manual),
            cancellation.clone(),
        ),
        stop
    );
    let record = outcome.expect("the summary is still written");
    assert_eq!(record.source, CompactionSource::Summarizer);
    assert!(the_summary_message(&messages).contains("the summary"));
}

/// An automatic compaction that finds its token fired ends before the summarizer is asked.
/// The checkpoint answers a fired token with `Ok(None)`, which must not hand the
/// conversation to the summarizer: its request would go out under a token already fired.
#[tokio::test]
async fn an_interrupt_before_the_summarizer_costs_no_request() {
    let provider = Arc::new(MockProvider::from_rounds(vec![text_round("unwanted")]));
    let (agent, store) =
        agent_with_checkpoint(Arc::clone(&provider) as Arc<dyn Provider>, false).await;
    let mut messages = conversation();
    agent.cells().session_id.set(
        store
            .create_session(None, "test-profile".to_string())
            .await
            .expect("create session"),
    );

    let cancellation = CancellationToken::new();
    cancellation.cancel();
    let error = agent
        .compact_session(
            &mut messages,
            CompactRequest::new(CompactionTrigger::Reactive),
            cancellation,
        )
        .await
        .expect_err("a fired token ends an automatic compaction");

    assert!(matches!(error, MekaError::Interrupted), "{error:?}");
    assert!(
        provider.completions().is_empty(),
        "the summarizer must not have been called"
    );
}

/// A redaction the summarizer's request reports is counted on the session like one during
/// a turn, or `/status` under-reports on exactly the largest requests Meka sends.
#[tokio::test]
async fn a_redaction_during_compaction_is_counted() {
    let provider = Arc::new(MockProvider::from_rounds(vec![vec![
        MockEvent::Redaction {
            images: 3,
            bytes: 6_000_000,
            positions: Vec::new(),
        },
        MockEvent::Text {
            text: "summary".to_string(),
        },
        MockEvent::MessageEnd {
            stop_reason: MockStopReason::EndTurn,
        },
    ]]));
    let (agent, store) = agent_with_checkpoint(provider, false).await;
    let mut messages = conversation();

    compact(
        &agent,
        &store,
        &mut messages,
        CompactRequest::new(CompactionTrigger::Reactive),
    )
    .await;

    let snapshot = agent.session_stats_snapshot();
    assert_eq!(snapshot.redactions, 1);
    assert_eq!(snapshot.redacted_images, 3);
    assert_eq!(snapshot.redacted_bytes, 6_000_000);
}

/// A model that never submits must not compact forever. The cap ends the loop, and the run
/// still yields a summary, from the summarizer, rather than failing. The text each round
/// opened with is exactly what must not become the summary: it is a sentence about work in
/// progress, cut off by the cap.
#[tokio::test]
async fn the_iteration_cap_ends_a_checkpoint_that_never_submits() {
    let mut rounds = Vec::new();
    for index in 0..CHECKPOINT_MAX_ITERATIONS {
        rounds.push(vec![
            MockEvent::Text {
                text: format!("thinking {index}"),
            },
            MockEvent::ToolUseStart {
                id: format!("call-{index}"),
                name: "memory_write".to_string(),
            },
            MockEvent::ToolUseEnd {
                input: serde_json::json!({"name": "note"}),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::ToolUse,
            },
        ]);
    }
    rounds.push(text_round("the summarizer's account"));
    let provider = Arc::new(MockProvider::from_rounds(rounds));
    let (agent, store) = agent_with_checkpoint(provider, true).await;
    let mut messages = conversation();

    let outcome = compact(
        &agent,
        &store,
        &mut messages,
        CompactRequest::new(CompactionTrigger::Reactive),
    )
    .await;

    assert_eq!(outcome.source, CompactionSource::Summarizer);
    let summary = messages.as_slice()[0].wire_text();
    assert!(!summary.contains("thinking 7"), "{summary}");
    // The registry here is empty, so `memory_write` was refused as unavailable and nothing
    // may be claimed as written.
    assert!(outcome.memories_written.is_empty());
}

/// Compaction rewrites the head of the conversation; every subsequent one summarizes the
/// previous summary. The count is what tells the model how far from the original it is.
#[tokio::test]
async fn each_compaction_advances_the_generation() {
    let provider = Arc::new(MockProvider::from_rounds(vec![
        text_round("first"),
        text_round("second"),
    ]));
    let (agent, store) = agent_with_checkpoint(provider, false).await;
    agent.cells().session_id.set(
        store
            .create_session(None, "test-profile".to_string())
            .await
            .expect("create session"),
    );
    let mut messages = conversation();

    assert_eq!(
        agent
            .compaction_generation(agent.session_id().expect("session"))
            .await,
        0
    );
    for expected in 1..=2 {
        agent
            .compact_session(
                &mut messages,
                CompactRequest::new(CompactionTrigger::Manual),
                CancellationToken::new(),
            )
            .await
            .expect("compaction");
        assert_eq!(
            agent
                .compaction_generation(agent.session_id().expect("session"))
                .await,
            expected
        );
    }

    // The database is the authority the in-memory counter is seeded from, and
    // `prune_compacted_events` has already dropped the earlier boundary from the log.
    assert_eq!(
        store
            .count_compactions(agent.session_id().expect("session"))
            .await
            .expect("count"),
        2
    );
}

#[test]
fn a_checkpoint_recommends_only_the_tools_in_its_request() {
    let request = CompactRequest::new(CompactionTrigger::Manual);
    for names in [vec![], vec!["memory_write"], vec![
        "scratchpad_write",
        "conversation_search",
    ]] {
        let available = prompt::AvailableTools::new(names.iter().map(|name| (*name).to_string()));
        let text = checkpoint_instruction(&request, &available);
        assert!(text.contains("context_replace"));
        for name in [
            "memory_write",
            "scratchpad_write",
            "conversation_search",
            "conversation_read",
        ] {
            assert_eq!(text.contains(name), names.contains(&name), "{text}");
        }
    }
}

#[tokio::test]
async fn every_compaction_restores_live_state_only_after_its_save_succeeds() {
    for origin in [
        CompactionTrigger::Manual,
        CompactionTrigger::Requested,
        CompactionTrigger::Reactive,
        CompactionTrigger::Proactive,
        CompactionTrigger::Emergency,
    ] {
        let temporary = tempfile::tempdir().expect("tempdir");
        let path = temporary.path().join("meka.db");
        let body = "history ".repeat(600);
        let provider = Arc::new(MockProvider::from_rounds(
            (0..5)
                .map(|_| text_round(&body))
                .chain([
                    text_round("A task summary."),
                    text_round("A task summary."),
                    text_round("continued"),
                ])
                .collect(),
        ));
        let (mut agent, store) = crate::tests::agent_at_for_test(provider.clone(), &path).await;
        agent
            .tool_registry
            .register_for_test(Arc::new(StubTool {
                name: "memory_read".into(),
                calls: Arc::new(std::sync::Mutex::new(Vec::new())),
            }))
            .expect("memory tool");
        agent.memories =
            store.memory_store(true, meka_base::config::MEMORY_INLINE_MAX_BYTES_DEFAULT);
        let note = |body: &str| meka_store::memory::WriteRequest {
            name: "standing-note".into(),
            description: Some("Current constraints".into()),
            priority: Some(0),
            tags: None,
            body: Some(body.into()),
            load: Some(meka_base::memory::Load::Inline),
            ..meka_store::memory::WriteRequest::default()
        };
        agent
            .memories
            .write(note("INITIAL CONSTRAINT"))
            .await
            .expect("memory");
        let mut messages = Conversation::new();
        for _ in 0..5 {
            agent
                .run_turn(
                    &mut messages,
                    TurnInput::from_parts(body.clone(), Vec::new()).expect("prompt"),
                    crate::TurnCancellation::new(),
                )
                .await
                .expect("turn");
        }
        let session_id = agent.session_id().expect("session");
        let before_world = agent.last_rendered_world.read().await.clone();
        let before_events = serde_json::to_value(messages.events()).expect("events");
        agent
            .memories
            .write(note("CURRENT CONSTRAINT"))
            .await
            .expect("changed memory");
        store
            .save_scratchpad_entry(session_id, "working-notes", "saved work")
            .await
            .expect("scratchpad");
        agent.set_provider(meka_provider::ResolvedProfile {
            provider: provider.clone(),
            profile: "test-profile".into(),
            context_window: 40_000,
            vision: false,
            max_output_tokens: None,
        });
        // The write fails after context collection, so advancing the snapshot before
        // persistence would claim the model received the new constraint even though
        // the rewrite rolls back.
        let database = rusqlite::Connection::open(&path).expect("connection");
        database.execute_batch("CREATE TRIGGER refuse_boundary BEFORE INSERT ON messages
                WHEN NEW.kind = 'compact_boundary' BEGIN SELECT RAISE(FAIL, 'fixture refusal'); END;")
            .expect("trigger");
        agent
            .compact_session(
                &mut messages,
                CompactRequest {
                    // A person's compaction keeps a tail only when asked for one.
                    keep_recent: (origin == CompactionTrigger::Manual).then_some(true),
                    ..CompactRequest::new(origin)
                },
                CancellationToken::new(),
            )
            .await
            .expect_err("the boundary write fails");
        assert_eq!(*agent.last_rendered_world.read().await, before_world);
        assert_eq!(
            serde_json::to_value(messages.events()).expect("events"),
            before_events
        );
        database
            .execute_batch("DROP TRIGGER refuse_boundary")
            .expect("remove trigger");
        let outcome = agent
            .compact_session(
                &mut messages,
                CompactRequest {
                    // A person's compaction keeps a tail only when asked for one.
                    keep_recent: (origin == CompactionTrigger::Manual).then_some(true),
                    ..CompactRequest::new(origin)
                },
                CancellationToken::new(),
            )
            .await
            .expect("compaction");
        assert!(outcome.kept_recent, "the fixture exercises a retained tail");
        let summary = messages.as_slice()[0].wire_text();
        for text in [
            "CURRENT CONSTRAINT",
            "[Permission context]",
            "Image input: disabled",
            "working-notes",
        ] {
            assert!(
                summary.contains(text),
                "{origin:?}: missing {text}: {summary}"
            );
        }
        assert!(!summary.contains("INITIAL CONSTRAINT"), "{summary}");
        assert!(
            !summary.contains("[Context budget]"),
            "the old occupancy is not current"
        );
        let restored_world = agent
            .read_world_snapshot(session_id, agent.cells.permission.get())
            .await;
        assert_eq!(
            *agent.last_rendered_world.read().await,
            Some(restored_world)
        );
        agent
            .run_turn(
                &mut messages,
                TurnInput::from_parts("continue".into(), Vec::new()).expect("prompt"),
                crate::TurnCancellation::new(),
            )
            .await
            .expect("next turn");
        let requests = provider.streams();
        let opening = requests
            .last()
            .expect("next request")
            .messages
            .last()
            .expect("opening")
            .wire_text();
        assert!(
            !opening.contains("[Memory]"),
            "unchanged world state is not repeated: {opening}"
        );
    }
}

/// A checklist tool that panics when it runs.
struct PanicsWhenRead;

#[async_trait::async_trait]
impl meka_tools::Tool for PanicsWhenRead {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "checklist_read".to_string(),
            description: "test".to_string(),
            parameters: serde_json::json!({"type": "object", "properties": {}}),
            ..Default::default()
        }
    }

    fn required_permission(&self) -> meka_base::permission::Permission {
        meka_base::permission::Permission::Read
    }

    async fn execute(
        &self,
        _input: serde_json::Value,
        _context: meka_tools::ToolContext,
    ) -> Result<meka_tools::ToolOutput> {
        panic!("a tool that panics")
    }
}

/// A checkpoint tool that panics is answered as a round's tool that panics is: the call fails,
/// and the compaction goes on, on the task that ran it.
#[tokio::test]
async fn a_checkpoint_tool_that_panics_does_not_take_the_compactions_task_down() {
    let provider = Arc::new(MockProvider::from_rounds(vec![
        vec![
            MockEvent::ToolUseStart {
                id: "call-1".to_string(),
                name: "checklist_read".to_string(),
            },
            MockEvent::ToolUseEnd {
                input: serde_json::json!({}),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::ToolUse,
            },
        ],
        replace_round("the summary", None),
        text_round("summarized separately"),
    ]));
    let (agent, store) = agent_with_checkpoint(provider, true).await;
    agent
        .tool_registry
        .register_for_test(Arc::new(PanicsWhenRead))
        .expect("register");
    agent.cells().session_id.set(
        store
            .create_session(None, "test-profile".to_string())
            .await
            .expect("create session"),
    );
    let ran = tokio::spawn(async move {
        let mut messages = conversation();
        agent
            .compact_session(
                &mut messages,
                CompactRequest::new(CompactionTrigger::Reactive),
                CancellationToken::new(),
            )
            .await
            .map(drop)
    })
    .await;
    assert!(
        matches!(ran, Ok(Ok(()))),
        "the task that ran the compaction lived through its checkpoint's call and compacted: \
         {ran:?}"
    );
}
