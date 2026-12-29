use super::*;

#[tokio::test]
async fn mock_provider_drains_one_round_per_stream_call() {
    let provider = MockProvider::from_rounds(vec![
        vec![
            MockEvent::Text {
                text: "hello".into(),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::EndTurn,
            },
        ],
        vec![MockEvent::Text {
            text: "second".into(),
        }],
    ]);

    let (tx, mut rx) = mpsc::channel(8);
    provider
        .stream(
            CompletionRequest::new("", &[], &[]),
            tx,
            CancellationToken::new(),
        )
        .await
        .expect("first round");
    // First round emits two events then the channel sender drops.
    assert!(matches!(
        rx.recv().await,
        Some(StreamEvent::TextDelta(ref t)) if t == "hello"
    ));
    assert!(matches!(
        rx.recv().await,
        Some(StreamEvent::MessageEnd { .. })
    ));

    // Second call drains the second round.
    let (tx2, mut rx2) = mpsc::channel(8);
    provider
        .stream(
            CompletionRequest::new("", &[], &[]),
            tx2,
            CancellationToken::new(),
        )
        .await
        .expect("second round");
    assert!(matches!(
        rx2.recv().await,
        Some(StreamEvent::TextDelta(ref t)) if t == "second"
    ));
}

#[tokio::test]
async fn mock_provider_completes_when_script_exhausted() {
    let provider = MockProvider::from_rounds(vec![]);
    let (tx, mut rx) = mpsc::channel(8);
    provider
        .stream(
            CompletionRequest::new("", &[], &[]),
            tx,
            CancellationToken::new(),
        )
        .await
        .expect("empty script");
    assert!(rx.recv().await.is_none(), "exhausted script emits nothing");
}

/// `Fail` returns `Err(MekaError::Provider(_))` from [`Provider::stream`], preceded by the
/// `StreamEvent::Error` every real driver sends before its typed return. The agent loop turns
/// the typed error into a non-Interrupted `run_turn` error, which the ACP layer maps to a
/// JSON-RPC `internal_error` response.
#[tokio::test]
async fn mock_provider_fail_event_returns_error() {
    let provider = MockProvider::from_rounds(vec![vec![MockEvent::Fail {
        message: "boom".into(),
    }]]);
    let (tx, mut rx) = mpsc::channel(8);
    let result = provider
        .stream(
            CompletionRequest::new("", &[], &[]),
            tx,
            CancellationToken::new(),
        )
        .await;
    let error = result.expect_err("Fail must propagate as Err");
    assert!(
        matches!(&error, meka_base::error::MekaError::Provider(message) if message == "boom"),
        "unexpected error: {error:?}"
    );
    // The error rides the channel first, then the channel closes. `Agent` depends on that
    // ordering: its `StreamEvent::Error` arm deliberately does not return, because the typed
    // error arriving from the join handle is the one carrying the retry classification.
    assert!(
        matches!(rx.recv().await, Some(StreamEvent::Error(message)) if message == "boom"),
        "Fail must announce itself on the stream before returning",
    );
    assert!(rx.recv().await.is_none(), "and then the stream is over");
}

/// `FailRetryable` returns `Err(MekaError::RetryableProvider { .. })` carrying the configured
/// `retry_after`. It mirrors `Fail`'s shape, including the preceding `StreamEvent::Error`, but
/// with the typed variant `Agent::run_streaming`'s retry loop pattern-matches on.
#[tokio::test]
async fn mock_provider_fail_retryable_event_returns_typed_error() {
    let provider = MockProvider::from_rounds(vec![vec![MockEvent::FailRetryable {
        message: "overloaded".into(),
        retry_after_secs: Some(3),
    }]]);
    let (tx, mut rx) = mpsc::channel(8);
    let result = provider
        .stream(
            CompletionRequest::new("", &[], &[]),
            tx,
            CancellationToken::new(),
        )
        .await;
    match result.expect_err("FailRetryable must propagate as Err") {
        meka_base::error::MekaError::RetryableProvider {
            message,
            retry_after,
            ..
        } => {
            assert_eq!(message, "overloaded");
            assert_eq!(retry_after, Some(std::time::Duration::from_secs(3)));
        }
        other => panic!("expected RetryableProvider, got {other:?}"),
    }
    assert!(
        matches!(rx.recv().await, Some(StreamEvent::Error(message)) if message == "overloaded"),
        "FailRetryable must announce itself on the stream before returning",
    );
    assert!(rx.recv().await.is_none(), "and then the stream is over");
}

/// `complete` folds one round into a message, preserving block order: text that preceded a tool
/// call stays ahead of it and text between two calls stays between them. Sub-agents take this
/// path, so a reordering here would show up as a sub-agent's narration landing after its work.
#[tokio::test]
async fn mock_provider_complete_folds_a_round_preserving_block_order() {
    let provider = MockProvider::from_rounds(vec![
        vec![
            MockEvent::Text {
                text: "before ".into(),
            },
            MockEvent::ToolUseStart {
                id: "call-1".into(),
                name: "file_read".into(),
            },
            MockEvent::ToolUseEnd {
                input: serde_json::json!({"path": "a.txt"}),
            },
            MockEvent::Text {
                text: "after".into(),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::ToolUse,
            },
        ],
        vec![MockEvent::Text {
            text: "second round".into(),
        }],
    ]);

    let crate::Completion { message, stop, .. } = provider
        .complete(
            CompletionRequest::new("", &[], &[]),
            tokio_util::sync::CancellationToken::new(),
        )
        .await
        .expect("complete");
    assert!(matches!(message.role, Role::Assistant));
    assert_eq!(message.content.len(), 3);
    assert!(matches!(&message.content[0], ContentBlock::Text { text, .. } if text == "before "));
    assert!(
        matches!(&message.content[1], ContentBlock::ToolUse { id, name, .. } if id == "call-1" && name == "file_read")
    );
    assert!(matches!(&message.content[2], ContentBlock::Text { text, .. } if text == "after"));
    assert_eq!(stop.reason, StopReason::ToolUse);

    // The queue is shared with `stream`, so the first round is gone for both paths.
    let message = provider
        .complete(
            CompletionRequest::new("", &[], &[]),
            tokio_util::sync::CancellationToken::new(),
        )
        .await
        .expect("second round")
        .message;
    assert!(
        matches!(&message.content[0], ContentBlock::Text { text, .. } if text == "second round")
    );
}

/// An exhausted script yields an empty assistant message rather than an error, matching
/// `stream`'s "drains nothing, returns Ok" behavior.
#[tokio::test]
async fn mock_provider_complete_on_exhausted_script_is_empty() {
    let provider = MockProvider::from_rounds(vec![]);
    let crate::Completion { message, stop, .. } = provider
        .complete(
            CompletionRequest::new("", &[], &[]),
            tokio_util::sync::CancellationToken::new(),
        )
        .await
        .expect("complete");
    assert!(message.content.is_empty());
    assert_eq!(stop.reason, StopReason::EndTurn);
}

/// A scripted explanation is the explanation of the stop the end after it states, streamed and
/// whole alike: one scripted after the end is no stop's, in its round or a later one.
#[tokio::test]
async fn a_scripted_explanation_is_its_round_s_stop_s_on_both_paths() {
    let declined = || {
        vec![
            MockEvent::Explanation {
                text: "Flagged.".into(),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::Refusal,
            },
        ]
    };
    let late = || {
        vec![
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::EndTurn,
            },
            MockEvent::Explanation {
                text: "Too late.".into(),
            },
        ]
    };
    let ended = || {
        vec![MockEvent::MessageEnd {
            stop_reason: MockStopReason::EndTurn,
        }]
    };
    let provider = MockProvider::from_rounds(vec![
        declined(),
        late(),
        ended(),
        declined(),
        late(),
        ended(),
    ]);
    let declined_stop = crate::Stop {
        explanation: Some("Flagged.".to_string()),
        ..crate::Stop::of(StopReason::Refusal)
    };

    let (tx, mut rx) = mpsc::channel(8);
    provider
        .stream(
            CompletionRequest::new("", &[], &[]),
            tx,
            CancellationToken::new(),
        )
        .await
        .expect("stream");
    assert!(matches!(
        rx.recv().await,
        Some(StreamEvent::MessageEnd { stop }) if stop == declined_stop
    ));
    assert!(rx.recv().await.is_none(), "the explanation is no event");
    for _ in 0..2 {
        let (tx, mut rx) = mpsc::channel(8);
        provider
            .stream(
                CompletionRequest::new("", &[], &[]),
                tx,
                CancellationToken::new(),
            )
            .await
            .expect("stream");
        assert!(matches!(
            rx.recv().await,
            Some(StreamEvent::MessageEnd { stop }) if stop == crate::Stop::of(StopReason::EndTurn)
        ));
    }

    for expected in [
        declined_stop,
        crate::Stop::of(StopReason::EndTurn),
        crate::Stop::of(StopReason::EndTurn),
    ] {
        let crate::Completion { stop, .. } = provider
            .complete(
                CompletionRequest::new("", &[], &[]),
                CancellationToken::new(),
            )
            .await
            .expect("complete");
        assert_eq!(stop, expected);
    }
}

/// `ThinkingDelta` + `ThinkingComplete` map straight through to the same-named `StreamEvent`
/// variants. The agent loop collapses the pair into a single `EngineEvent::ThinkingBlock`, which
/// ACP renders as a `SessionUpdate::AgentThoughtChunk` notification.
#[tokio::test]
async fn mock_provider_emits_thinking_delta_and_complete() {
    let provider = MockProvider::from_rounds(vec![vec![
        MockEvent::ThinkingDelta {
            text: "let me think...".into(),
        },
        MockEvent::ThinkingComplete { opaque: None },
        MockEvent::Text {
            text: "done".into(),
        },
        MockEvent::MessageEnd {
            stop_reason: MockStopReason::EndTurn,
        },
    ]]);

    let (tx, mut rx) = mpsc::channel(8);
    provider
        .stream(
            CompletionRequest::new("", &[], &[]),
            tx,
            CancellationToken::new(),
        )
        .await
        .expect("stream");
    assert!(matches!(
        rx.recv().await,
        Some(StreamEvent::ThinkingDelta(ref t)) if t == "let me think..."
    ));
    assert!(matches!(
        rx.recv().await,
        Some(StreamEvent::ThinkingComplete { opaque: None, .. })
    ));
    assert!(matches!(
        rx.recv().await,
        Some(StreamEvent::TextDelta(ref t)) if t == "done"
    ));
    assert!(matches!(
        rx.recv().await,
        Some(StreamEvent::MessageEnd { .. })
    ));
}

/// A round scripted to wait for a file is answered only once the file is written, however long
/// the clock runs before, and a stop cuts the wait as it cuts a sleep.
#[tokio::test(start_paused = true)]
async fn a_round_waiting_for_a_file_answers_once_it_is_written_and_a_stop_cuts_it() {
    let directory = tempfile::tempdir().expect("tempdir");
    let released = directory.path().join("released");
    let provider = std::sync::Arc::new(MockProvider::from_rounds(vec![
        vec![
            MockEvent::WaitForFile {
                path: released.clone(),
            },
            MockEvent::Text {
                text: "after".into(),
            },
        ],
        vec![MockEvent::WaitForFile {
            path: directory.path().join("never"),
        }],
    ]));

    let completing = tokio::spawn({
        let provider = std::sync::Arc::clone(&provider);
        async move {
            provider
                .complete(
                    CompletionRequest::new("", &[], &[]),
                    CancellationToken::new(),
                )
                .await
        }
    });
    // A second of the paused clock: a hundred looks for the file, none of them finding it.
    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    assert!(!completing.is_finished(), "the round waits for its file");
    std::fs::write(&released, "").expect("write the file");
    let completion = completing.await.expect("join").expect("the round");
    assert!(
        matches!(&completion.message.content[..], [ContentBlock::Text { text, .. }] if text == "after"),
        "{completion:?}"
    );

    let stop = CancellationToken::new();
    let streaming = tokio::spawn({
        let provider = std::sync::Arc::clone(&provider);
        let stop = stop.clone();
        let (tx, _rx) = mpsc::channel(8);
        async move {
            provider
                .stream(CompletionRequest::new("", &[], &[]), tx, stop)
                .await
        }
    });
    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    stop.cancel();
    let stopped = tokio::time::timeout(std::time::Duration::from_secs(1), streaming)
        .await
        .expect("the stop ends the wait")
        .expect("join");
    assert!(
        matches!(stopped, Err(meka_base::error::MekaError::Interrupted)),
        "{stopped:?}"
    );
}
