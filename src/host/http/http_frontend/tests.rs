use super::*;

/// Wait until `count` approval prompts are parked, rather than sleeping and betting that
/// the spawned task has registered its entry by then.
async fn wait_for_pending(frontend: &HttpFrontend, count: usize) {
    for _ in 0..2000 {
        if frontend
            .pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len()
            == count
        {
            return;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    panic!("{count} pending permission request(s) never registered");
}
use meka_base::frontend::{ElicitationKind, ElicitationPrompt, Frontend, FrontendEvent};

/// `subscriber_count` has to see a re-attached second consumer, because that count is the only
/// thing standing between one slow reader and everyone else's turn.
///
/// The SSE stream task cancels the turn when a consumer lags, and must not do so
/// unconditionally: turn events are a broadcast, so a re-attached client or a second consumer
/// is a separate receiver, and one slow reader would kill the turn out from under the client
/// that is keeping up. The guard is `subscriber_count() <= 1`. This pins the count's semantics,
/// including the part the guard depends on: the lagging receiver, which is about to be dropped,
/// is still included while it lives, which is why the threshold is `<= 1` rather than `== 0`.
#[tokio::test]
async fn subscriber_count_sees_every_live_consumer_of_a_turn() {
    let frontend = HttpFrontend::new();
    assert_eq!(
        frontend.subscriber_count(),
        0,
        "no stream installed yet, so nobody is reading"
    );

    let (first, _ids) = frontend.install_stream(
        16,
        16,
        Duration::from_secs(1),
        uuid::Uuid::from_u128(0xfeed),
        Opener {
            holds: true,
            renders: true,
        },
    );
    assert_eq!(frontend.subscriber_count(), 1, "the turn's own consumer");

    let second = frontend
        .attach_stream(None, false, false)
        .expect("a live stream accepts a re-attach");
    assert_eq!(
        frontend.subscriber_count(),
        2,
        "a re-attached client is a second receiver; canceling on the first one's lag would \
             take the turn away from it"
    );

    drop(second);
    assert_eq!(
        frontend.subscriber_count(),
        1,
        "and once it goes, the lagging consumer speaks for the whole turn again"
    );
    drop(first);
    assert_eq!(frontend.subscriber_count(), 0);
}

/// A turn nobody opened over SSE (an inbox turn here) has nobody to wait on unless a feed
/// reader said it would answer. A bare subscriber is a bridge or a UI with no prompt to show,
/// so it is refused without asking; an attendee is asked.
#[tokio::test]
async fn a_bare_subscriber_is_refused_where_an_attendee_is_asked() {
    let frontend = Arc::new(HttpFrontend::new());
    frontend.install_feed(
        uuid::Uuid::nil(),
        &FeedWiring::bare(16, 16, Duration::from_secs(30)),
    );
    let (_receiver, _ids) = frontend.begin_turn(
        uuid::Uuid::from_u128(0x1),
        TurnStarter::Inbox {
            item_ids: Vec::new(),
        },
        Opener::DRIVER,
        Duration::from_secs(30),
        16,
    );
    let request = || PermissionRequest {
        tool_name: "file_write".into(),
        primary_param: None,
        input: serde_json::Value::Null,
        cancellation: tokio_util::sync::CancellationToken::new(),
        tool_call: None,
        subagent_id: None,
    };

    let _bare = frontend
        .attach_stream(None, false, false)
        .expect("feed installed");
    let refused = tokio::time::timeout(
        Duration::from_secs(5),
        frontend.request_permission(request()),
    )
    .await
    .expect("a bare subscriber must not park the prompt");
    assert_eq!(refused, PermissionOutcome::Deny);

    let attendee = frontend
        .attach_stream(None, true, false)
        .expect("feed installed");
    let asked = tokio::spawn({
        let frontend = Arc::clone(&frontend);
        async move { frontend.request_permission(request()).await }
    });
    wait_for_pending(&frontend, 1).await;
    let request_id = frontend
        .pending
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .keys()
        .next()
        .cloned()
        .expect("one parked prompt");
    assert!(frontend.resolve_permission(&request_id, PermissionResolution::Allow));
    assert_eq!(asked.await.expect("join"), PermissionOutcome::Allow);
    drop(attendee);
}

/// `supports_permission_prompts` speaks for the streaming client, which is the one a session
/// declares it for. An attendee made the opposite declaration itself, per connection, so it is
/// asked on a session whose creator (a bridge, say) said it had nobody to ask.
#[tokio::test]
async fn an_attendee_is_asked_on_a_session_that_declared_no_prompts() {
    let frontend = Arc::new(HttpFrontend::with_capabilities(SessionCapabilities {
        supports_permission_prompts: false,
        ..Default::default()
    }));
    frontend.install_feed(
        uuid::Uuid::nil(),
        &FeedWiring::bare(16, 16, Duration::from_secs(30)),
    );
    let (_receiver, _ids) = frontend.begin_turn(
        uuid::Uuid::from_u128(0x5),
        TurnStarter::Inbox {
            item_ids: Vec::new(),
        },
        Opener::DRIVER,
        Duration::from_secs(30),
        16,
    );
    let attendee = frontend
        .attach_stream(None, true, false)
        .expect("feed installed");
    let asked = tokio::spawn({
        let frontend = Arc::clone(&frontend);
        async move {
            frontend
                .request_permission(PermissionRequest {
                    tool_name: "file_write".into(),
                    primary_param: None,
                    input: serde_json::Value::Null,
                    cancellation: tokio_util::sync::CancellationToken::new(),
                    tool_call: None,
                    subagent_id: None,
                })
                .await
        }
    });
    wait_for_pending(&frontend, 1).await;
    let request_id = frontend
        .pending
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .keys()
        .next()
        .cloned()
        .expect("one parked prompt");
    assert!(frontend.resolve_permission(&request_id, PermissionResolution::Allow));
    assert_eq!(asked.await.expect("join"), PermissionOutcome::Allow);
    drop(attendee);
}

/// A live view opens with `tool_call.executing` for a command and closes with its completion.
/// Output arriving after that, which is what a command run with `background: true` produces
/// for as long as it runs, is dropped rather than stamped with whatever turn is running then;
/// so is output of a call that never opened a view.
#[tokio::test]
async fn output_of_a_completed_or_unopened_call_is_dropped() {
    let frontend = HttpFrontend::new();
    frontend.install_feed(
        uuid::Uuid::nil(),
        &FeedWiring::bare(16, 16, Duration::from_secs(30)),
    );
    let (mut receiver, _ids) = frontend.begin_turn(
        uuid::Uuid::from_u128(0x6),
        TurnStarter::Client,
        Opener::DRIVER,
        Duration::from_secs(30),
        16,
    );
    let started = |id: &str, name: &str| FrontendEvent::ToolCallStarted {
        id: id.into(),
        name: name.into(),
        input: serde_json::Value::Null,
        display_summary: None,
        unparsed: None,
    };
    let output = |id: &str, chunk: &str| FrontendEvent::ToolCallOutputDelta {
        id: id.into(),
        chunk: chunk.into(),
    };
    let completed = |id: &str, name: &str| FrontendEvent::ToolCallCompleted {
        id: id.into(),
        name: name.into(),
        is_error: false,
        content: Vec::new(),
        metadata: None,
        display: None,
    };
    frontend.push_event(started("tu_1", "shell_execute"));
    frontend.push_event(output("tu_1", "live\n"));
    frontend.push_event(completed("tu_1", "shell_execute"));
    // The detached command keeps writing after its call returned its task id.
    frontend.push_event(output("tu_1", "late\n"));
    // A tool that does not stream never opens a view, so nothing of its id is relayed.
    frontend.push_event(started("tu_2", "file_read"));
    frontend.push_event(output("tu_2", "never\n"));
    frontend.push_event(output("tu_9", "unknown\n"));

    let mut seen = Vec::new();
    while let Ok(event) = receiver.try_recv() {
        seen.push(event);
    }
    let types: Vec<SseEventType> = seen.iter().map(|event| event.event_type).collect();
    assert_eq!(types, vec![
        SseEventType::TurnStarted,
        SseEventType::ToolCallExecuting,
        SseEventType::ToolCallOutputDelta,
        SseEventType::ToolCallCompleted,
        SseEventType::ToolCallExecuting,
    ]);
    assert_eq!(seen[2].data["chunk"], "live\n");
}

/// A prompt parked for an attendee is the attendee's to answer. When it leaves while a
/// streaming client that declared it shows no prompts stays connected, nobody is left who
/// will look, so once the grace is out the prompt is canceled rather than sat out for the
/// whole timeout on that client; a zero grace is out at once.
#[tokio::test]
async fn a_prompt_parked_for_an_attendee_is_canceled_when_it_leaves_though_a_client_stays() {
    let frontend = Arc::new(HttpFrontend::with_capabilities(SessionCapabilities {
        supports_permission_prompts: false,
        ..Default::default()
    }));
    // The streaming client's own turn, with its stream held open for the whole test.
    let (_client, _ids) =
        frontend.install_stream(16, 16, Duration::ZERO, uuid::Uuid::from_u128(0x7), Opener {
            holds: true,
            renders: true,
        });
    let attendee = frontend
        .attach_stream(None, true, false)
        .expect("feed installed");
    let asked = tokio::spawn({
        let frontend = Arc::clone(&frontend);
        async move { frontend.request_permission(prompt_for_test()).await }
    });
    wait_for_pending(&frontend, 1).await;
    drop(attendee);
    let outcome = tokio::time::timeout(Duration::from_secs(5), asked)
        .await
        .expect("nobody left who will look, so the prompt is not sat out")
        .expect("join");
    assert_eq!(outcome, PermissionOutcome::Canceled);
}

/// The attendee is the one waiting on the prompt, so its leaving cancels the prompt once the
/// reattach grace is out, the way a streaming client's disconnect does, rather than parking
/// the turn for the whole timeout. Under a zero grace, at once.
#[tokio::test]
async fn a_parked_prompt_is_canceled_when_the_last_attendee_leaves_and_the_grace_is_out() {
    let frontend = Arc::new(HttpFrontend::new());
    frontend.install_feed(uuid::Uuid::nil(), &FeedWiring::bare(16, 16, Duration::ZERO));
    let (_receiver, _ids) = frontend.begin_turn(
        uuid::Uuid::from_u128(0x2),
        TurnStarter::Background,
        Opener::DRIVER,
        Duration::ZERO,
        16,
    );
    let attendee = frontend
        .attach_stream(None, true, false)
        .expect("feed installed");
    let asked = tokio::spawn({
        let frontend = Arc::clone(&frontend);
        async move { frontend.request_permission(prompt_for_test()).await }
    });
    wait_for_pending(&frontend, 1).await;
    drop(attendee);
    let outcome = tokio::time::timeout(Duration::from_secs(5), asked)
        .await
        .expect("the prompt is canceled once nobody can answer it")
        .expect("join");
    assert_eq!(outcome, PermissionOutcome::Canceled);
}

/// Inside the grace, a parked prompt outlives its attendee: a tab that reloads finds the
/// prompt still parked and answers it, where cancel-on-disconnect would have failed the
/// call under it.
#[tokio::test]
async fn a_parked_prompt_outlives_its_attendee_inside_the_grace() {
    let frontend = Arc::new(HttpFrontend::new());
    frontend.install_feed(
        uuid::Uuid::nil(),
        &FeedWiring::bare(16, 16, Duration::from_secs(30)),
    );
    let (_receiver, _ids) = frontend.begin_turn(
        uuid::Uuid::from_u128(0x2),
        TurnStarter::Background,
        Opener::DRIVER,
        Duration::from_secs(30),
        16,
    );
    let attendee = frontend
        .attach_stream(None, true, false)
        .expect("feed installed");
    let asked = tokio::spawn({
        let frontend = Arc::clone(&frontend);
        async move { frontend.request_permission(prompt_for_test()).await }
    });
    wait_for_pending(&frontend, 1).await;
    drop(attendee);
    // Longer than the disconnect poll, so the poll has looked and left the prompt alone.
    tokio::time::sleep(DISCONNECT_POLL_INTERVAL * 3).await;
    assert_eq!(
        frontend.requests_pending(),
        1,
        "still parked inside the grace"
    );
    assert!(!asked.is_finished(), "and still waiting on an answer");

    let _back = frontend
        .attach_stream(None, true, false)
        .expect("feed installed");
    let request_id = meka_base::sync::lock(&frontend.pending)
        .keys()
        .next()
        .cloned()
        .expect("the parked prompt");
    frontend.resolve_permission(&request_id, PermissionResolution::Allow);
    let outcome = tokio::time::timeout(Duration::from_secs(5), asked)
        .await
        .expect("answered")
        .expect("join");
    assert_eq!(outcome, PermissionOutcome::Allow);
}

/// A prompt parked with no turn live on the feed, as a detached sub-agent's is after the
/// parent's turn ended, gets the feed's grace rather than none.
#[tokio::test]
async fn a_prompt_parked_between_turns_outlives_its_attendee_inside_the_grace() {
    let frontend = Arc::new(HttpFrontend::new());
    frontend.install_feed(
        uuid::Uuid::nil(),
        &FeedWiring::bare(16, 16, Duration::from_secs(30)),
    );
    let attendee = frontend
        .attach_stream(None, true, false)
        .expect("feed installed");
    let asked = tokio::spawn({
        let frontend = Arc::clone(&frontend);
        async move { frontend.request_permission(prompt_for_test()).await }
    });
    wait_for_pending(&frontend, 1).await;
    drop(attendee);
    tokio::time::sleep(DISCONNECT_POLL_INTERVAL * 3).await;
    assert_eq!(
        frontend.requests_pending(),
        1,
        "still parked inside the grace"
    );
    assert!(!asked.is_finished());
    let request_id = meka_base::sync::lock(&frontend.pending)
        .keys()
        .next()
        .cloned()
        .expect("the parked prompt");
    frontend.resolve_permission(&request_id, PermissionResolution::Deny);
    let outcome = tokio::time::timeout(Duration::from_secs(5), asked)
        .await
        .expect("answered")
        .expect("join");
    assert_eq!(outcome, PermissionOutcome::Deny);
}

/// A sub-agent's feed ends with its run, at the terminal, whoever still holds the frontend:
/// a detached tool's task keeping it alive does not keep a feed open that has nothing left
/// to say, and the route stops attaching to it.
#[tokio::test]
async fn a_sub_agents_feed_leaves_the_registry_at_its_terminal() {
    let children: ChildFeeds = Default::default();
    let root = Arc::new(HttpFrontend::new());
    root.install_feed(uuid::Uuid::from_u128(0x1), &FeedWiring {
        children: Some(Arc::clone(&children)),
        ..FeedWiring::bare(16, 16, Duration::from_secs(30))
    });
    let child = uuid::Uuid::from_u128(0x2);
    let root_as_frontend: Arc<dyn Frontend> = Arc::clone(&root) as Arc<dyn Frontend>;
    let child_frontend = root.for_subagent(root_as_frontend, child, Some("tu_1".into()), true);
    let turn_id = uuid::Uuid::from_u128(0x20);
    child_frontend
        .emit(FrontendEvent::TurnStarted { turn_id })
        .await;
    let feed = meka_base::sync::lock(&children)
        .get(&child)
        .cloned()
        .expect("registered while it runs");
    let attachment = feed.attach_stream(None, false, false).expect("attaches");
    child_frontend
        .emit(FrontendEvent::TurnEnded {
            turn_id,
            ending: meka_base::turn::TurnEnding::succeeded(
                meka_base::conversation::StopReason::EndTurn,
                meka_base::turn::TurnUsage::default(),
            ),
        })
        .await;
    assert!(
        meka_base::sync::lock(&children).get(&child).is_none(),
        "gone at the terminal, with the frontend still held"
    );
    let mut receiver = attachment.receiver;
    let mut seen = Vec::new();
    while let Ok(event) = receiver.recv().await {
        seen.push(event.event_type);
    }
    assert!(
        seen.contains(&SseEventType::TurnFinished),
        "a reader attached at the time still gets the terminal: {seen:?}"
    );
    drop(child_frontend);
}

/// A sub-agent's turn that failed on a spent login ends its feed with the route that signs the
/// account in, as every route of this API words it.
#[test]
fn a_sub_agent_s_failed_terminal_words_a_spent_login_with_the_login_route() {
    let spent = meka_base::error::MekaError::AccountLoginSpent {
        account: "sub".to_string(),
        message: "refresh token expired".to_string(),
    };
    let (event_type, data) = subagent_terminal(
        uuid::Uuid::from_u128(0x20),
        uuid::Uuid::from_u128(0x2),
        &meka_base::turn::TurnEnding::failed(&spent, meka_base::turn::TurnUsage::default()),
    );
    assert_eq!(event_type, SseEventType::TurnFailed);
    let detail = data["error"]["detail"].as_str().unwrap_or_default();
    assert!(
        detail.contains("POST /v1/accounts/sub/login") && !detail.contains("meka account"),
        "{data}"
    );
}

/// The opening is re-issued to a reader that has not had it and to no other: one joining or
/// resuming from behind it once the ring has let it go, never one the replay hands it to or
/// one resuming from past it.
#[tokio::test]
async fn a_turn_s_opening_is_re_issued_only_to_a_reader_that_has_not_had_it() {
    let opening = || FrontendEvent::MessageAppended {
        message: meka_base::conversation::Message::turn_opening(
            "[Context]",
            vec![meka_base::conversation::ContentBlock::Text {
                text: "hi".into(),
                provider_fields: None,
            }],
            Vec::new(),
        ),
        outcomes: Vec::new(),
        late: Vec::new(),
    };
    let frontend_with_ring = |ring: usize| {
        let frontend = HttpFrontend::new();
        frontend.install_feed(
            uuid::Uuid::from_u128(0x1),
            &FeedWiring::bare(16, ring, Duration::from_secs(30)),
        );
        frontend.begin_turn(
            uuid::Uuid::from_u128(0x20),
            TurnStarter::Client,
            Opener::DRIVER,
            Duration::from_secs(30),
            ring,
        );
        frontend
    };
    let handed = |frontend: &HttpFrontend, last: Option<u64>| {
        frontend
            .attach_stream(last, false, false)
            .expect("feed installed")
            .turn_opening
            .is_some()
    };

    // Ids from the first: the turn.started, then the opening, then a delta.
    let roomy = frontend_with_ring(16);
    roomy.push_event(opening());
    roomy.push_event(FrontendEvent::AssistantTextDelta("a".into()));
    let first = roomy.first_event_id();
    assert!(!handed(&roomy, None), "the replay carries it to a joiner");
    assert!(
        !handed(&roomy, Some(first)),
        "and to a reader resuming from behind it"
    );
    assert!(
        !handed(&roomy, Some(first + 1)),
        "a reader resuming from it has it"
    );
    assert!(
        !handed(&roomy, Some(first + 2)),
        "and so has one resuming from past it"
    );

    let tight = frontend_with_ring(1);
    tight.push_event(opening());
    tight.push_event(FrontendEvent::AssistantTextDelta("a".into()));
    let first = tight.first_event_id();
    assert!(
        handed(&tight, None),
        "the ring let it go, so a joiner is handed it"
    );
    assert!(
        handed(&tight, Some(first)),
        "and so is a reader resuming from behind it"
    );
    assert!(
        !handed(&tight, Some(first + 1)),
        "a reader resuming from it has it"
    );
    assert!(
        !handed(&tight, Some(first + 2)),
        "and so has one resuming from past it"
    );
}

/// A streaming client's turn installs its stream on the session's frontend, and a sub-agent
/// spawned under it, or under any turn after it, is registered through the wiring the
/// session was loaded with rather than the stream's bare one.
#[tokio::test]
async fn a_sub_agent_spawned_under_a_streaming_turn_has_a_feed() {
    let children: ChildFeeds = Default::default();
    let root = Arc::new(HttpFrontend::new());
    root.install_feed(uuid::Uuid::from_u128(0x1), &FeedWiring {
        children: Some(Arc::clone(&children)),
        ..FeedWiring::bare(16, 16, Duration::from_secs(30))
    });
    let (_client, _ids) = root.install_stream(
        16,
        16,
        Duration::from_secs(30),
        uuid::Uuid::from_u128(0x7),
        Opener {
            holds: true,
            renders: true,
        },
    );
    let child = uuid::Uuid::from_u128(0x2);
    let root_as_frontend: Arc<dyn Frontend> = Arc::clone(&root) as Arc<dyn Frontend>;
    let _child_frontend = root.for_subagent(root_as_frontend, child, Some("tu_1".into()), true);
    let under_the_stream = meka_base::sync::lock(&children).get(&child).is_some();
    let (_receiver, _ids) = root.begin_turn(
        uuid::Uuid::from_u128(0x8),
        TurnStarter::Client,
        Opener::DRIVER,
        Duration::from_secs(30),
        16,
    );
    let later = uuid::Uuid::from_u128(0x3);
    let root_as_frontend: Arc<dyn Frontend> = Arc::clone(&root) as Arc<dyn Frontend>;
    let _later_frontend = root.for_subagent(root_as_frontend, later, Some("tu_2".into()), true);
    let under_the_next_turn = meka_base::sync::lock(&children).get(&later).is_some();
    assert!(
        under_the_stream && under_the_next_turn,
        "registered under the streaming turn: {under_the_stream}; under the blocking turn \
             after it: {under_the_next_turn}"
    );
}

/// The prompt every parking test parks: a gated write with nothing to show.
fn prompt_for_test() -> PermissionRequest {
    PermissionRequest {
        tool_name: "file_write".into(),
        primary_param: None,
        input: serde_json::Value::Null,
        cancellation: tokio_util::sync::CancellationToken::new(),
        tool_call: None,
        subagent_id: None,
    }
}

/// An attendee declared that it renders what it is sent, reasoning deltas included, so a turn
/// it attends pays the same retry cost a streaming client's does. A subscriber that did not
/// attend keeps the retry.
#[tokio::test]
async fn an_attendee_costs_a_reasoning_turn_its_retry() {
    let frontend = Arc::new(HttpFrontend::with_capabilities(SessionCapabilities {
        supports_reasoning_stream: true,
        ..Default::default()
    }));
    frontend.install_feed(
        uuid::Uuid::nil(),
        &FeedWiring::bare(16, 16, Duration::from_secs(30)),
    );
    let (_receiver, _ids) = frontend.begin_turn(
        uuid::Uuid::from_u128(0x3),
        TurnStarter::Background,
        Opener::DRIVER,
        Duration::from_secs(30),
        16,
    );
    let _bare = frontend
        .attach_stream(None, false, false)
        .expect("feed installed");
    assert!(
        !frontend.retains_reasoning(),
        "a bare subscriber keeps the retry"
    );
    let attendee = frontend
        .attach_stream(None, true, false)
        .expect("feed installed");
    assert!(frontend.retains_reasoning(), "an attendee is a renderer");
    drop(attendee);
    assert!(!frontend.retains_reasoning());
}

/// Output deltas reach whoever is reading now, coalesced per call and flushed ahead of the
/// call's completion, and leave no trace behind: no id, so the ids around them stay dense, and
/// no place in the replay, so a reconnecting client gets the durable events alone.
#[tokio::test]
async fn a_transient_event_reaches_live_readers_but_never_the_replay() {
    let frontend = HttpFrontend::new();
    frontend.install_feed(
        uuid::Uuid::nil(),
        &FeedWiring::bare(16, 16, Duration::from_secs(30)),
    );
    let (mut receiver, _ids) = frontend.begin_turn(
        uuid::Uuid::from_u128(0x4),
        TurnStarter::Client,
        Opener::DRIVER,
        Duration::from_secs(30),
        16,
    );
    let output = |chunk: &str| FrontendEvent::ToolCallOutputDelta {
        id: "tu_1".into(),
        chunk: chunk.into(),
    };
    frontend.push_event(FrontendEvent::ToolCallStarted {
        id: "tu_1".into(),
        name: "shell_execute".into(),
        input: serde_json::Value::Null,
        display_summary: None,
        unparsed: None,
    });
    frontend.push_event(output("one\n"));
    // Inside the coalescing interval: buffered, not sent.
    frontend.push_event(output("two\n"));
    frontend.push_event(FrontendEvent::ToolCallCompleted {
        id: "tu_1".into(),
        name: "shell_execute".into(),
        is_error: false,
        content: Vec::new(),
        metadata: None,
        display: None,
    });
    frontend.push_event(FrontendEvent::AssistantTextDelta("done".into()));

    let mut seen = Vec::new();
    while let Ok(event) = receiver.try_recv() {
        seen.push(event);
    }
    let types: Vec<SseEventType> = seen.iter().map(|event| event.event_type).collect();
    assert_eq!(types, vec![
        SseEventType::TurnStarted,
        SseEventType::ToolCallExecuting,
        SseEventType::ToolCallOutputDelta,
        SseEventType::ToolCallOutputDelta,
        SseEventType::ToolCallCompleted,
        SseEventType::AssistantTextDelta,
    ]);
    assert_eq!(seen[2].id, None);
    assert_eq!(seen[2].data["chunk"], "one\n");
    assert_eq!(
        seen[3].data["chunk"], "two\n",
        "the buffered remainder is flushed just ahead of the completion"
    );
    let first = frontend.first_event_id();
    assert_eq!(seen[4].id, Some(first + 2));
    assert_eq!(
        seen[5].id,
        Some(first + 3),
        "ids stay dense across transient events"
    );

    let backlog = frontend
        .attach_stream(None, false, false)
        .expect("feed installed")
        .backlog;
    assert_eq!(
        backlog.len(),
        4,
        "the replay holds the durable events alone"
    );
    assert!(backlog.iter().all(|event| !event.event_type.is_transient()));
}

/// A drain hands back what the turn said that its ending is built from, the last of its usages
/// among it, and leaves nothing of it for the turn after.
#[tokio::test]
async fn a_drain_hands_back_the_turn_s_facts_and_starts_over() {
    let frontend = HttpFrontend::new();
    let turn_id = uuid::Uuid::from_u128(0x7);
    let usage = |input_tokens| meka_base::stats::TokenUsage {
        input_tokens,
        ..Default::default()
    };
    for event in [
        FrontendEvent::TurnStarted { turn_id },
        FrontendEvent::AssistantTextDelta("hello".into()),
        FrontendEvent::TokenUsage(usage(1)),
        FrontendEvent::Notice(Notice::warn("said once")),
        FrontendEvent::TokenUsage(usage(2)),
        FrontendEvent::PromptWithdrawn,
        FrontendEvent::TurnEnded {
            turn_id,
            ending: meka_base::turn::TurnEnding::succeeded(
                meka_base::conversation::StopReason::EndTurn,
                meka_base::turn::TurnUsage::default(),
            ),
        },
        FrontendEvent::TurnFinished,
    ] {
        frontend.emit(event).await;
    }
    let facts = frontend.drain();
    assert!(facts.started && facts.prompt_withdrawn);
    assert_eq!(facts.usage.map(|usage| usage.input_tokens), Some(2));
    assert_eq!(facts.notices.len(), 1);
    assert!(facts.endings.contains_key(&turn_id));

    let next = frontend.drain();
    assert!(!next.started && !next.prompt_withdrawn, "{next:?}");
    assert!(next.usage.is_none() && next.notices.is_empty() && next.endings.is_empty());
}

#[tokio::test]
async fn request_permission_returns_deny_and_records_notice() {
    let frontend = HttpFrontend::new();
    let outcome = frontend
        .request_permission(PermissionRequest {
            tool_name: "shell_execute".into(),
            primary_param: Some("rm /tmp/x".into()),
            input: serde_json::Value::Null,
            cancellation: tokio_util::sync::CancellationToken::new(),
            tool_call: None,
            subagent_id: None,
        })
        .await;
    assert_eq!(outcome, PermissionOutcome::Deny);
    let notice_count = frontend
        .drain()
        .notices
        .iter()
        .filter(|notice| {
            notice.text.contains("shell_execute")
                && notice.text.contains("refused without asking")
                && notice.text.contains("`attend=true`")
        })
        .count();
    assert_eq!(
        notice_count, 1,
        "blocking-mode deny must surface exactly one diagnostic Notice"
    );
}

/// A streaming client that declared it cannot show prompts must be denied immediately rather
/// than parked: the default path burns the full `APPROVAL_TIMEOUT` before denying anyway,
/// which is indistinguishable from a hang. Bounded well under that timeout so a regression to
/// the parking path fails here instead of passing slowly.
#[tokio::test]
async fn streaming_denies_immediately_when_prompts_are_unsupported() {
    let frontend = Arc::new(HttpFrontend::with_capabilities(SessionCapabilities {
        supports_permission_prompts: false,
        ..Default::default()
    }));
    let (_receiver, _ids) =
        frontend.install_stream(16, 16, Duration::from_secs(30), uuid::Uuid::nil(), Opener {
            holds: true,
            renders: true,
        });

    let outcome = tokio::time::timeout(
        Duration::from_secs(5),
        frontend.request_permission(PermissionRequest {
            tool_name: "shell_execute".into(),
            primary_param: Some("rm /tmp/x".into()),
            input: serde_json::Value::Null,
            cancellation: tokio_util::sync::CancellationToken::new(),
            tool_call: None,
            subagent_id: None,
        }),
    )
    .await
    .expect("must not park on the SSE channel");

    assert_eq!(outcome, PermissionOutcome::Deny);
    assert!(
        frontend
            .pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .is_empty(),
        "nothing should have been parked"
    );
    assert!(
        frontend
            .drain()
            .notices
            .iter()
            .any(|notice| notice.text.contains("supports_permission_prompts")),
        "the deny must explain itself in the response, not just in the timing"
    );
}

/// `meka session import` stores `capabilities_json` verbatim from a user-supplied archive, so
/// a hand-written or third-party one can be missing a flag. An absent flag has to mean parking:
/// silently refusing every gated call in an imported session is a worse failure than a
/// stall the operator can see.
#[test]
fn capabilities_json_missing_a_flag_defaults_to_supporting_prompts() {
    let partial: SessionCapabilities =
        serde_json::from_str(r#"{"supports_reasoning_stream":true}"#).expect("deserialize");
    assert!(partial.supports_reasoning_stream);
    assert!(partial.supports_permission_prompts);
}

#[tokio::test]
async fn sticky_allow_short_circuits_subsequent_requests() {
    let frontend = HttpFrontend::new();
    frontend.sticky.remember_allow("file_read");
    let outcome = frontend
        .request_permission(PermissionRequest {
            tool_name: "file_read".into(),
            primary_param: None,
            input: serde_json::Value::Null,
            cancellation: tokio_util::sync::CancellationToken::new(),
            tool_call: None,
            subagent_id: None,
        })
        .await;
    assert_eq!(
        outcome,
        PermissionOutcome::Allow,
        "tools in always_allowed must not re-prompt"
    );
    // No diagnostic notice should be emitted: the sticky path bypasses both the streaming
    // SSE pause and the blocking-mode refusal.
    assert!(
        frontend.drain().notices.is_empty(),
        "sticky allow must not emit a diagnostic Notice"
    );
}

#[tokio::test]
async fn sticky_deny_short_circuits_subsequent_requests() {
    let frontend = HttpFrontend::new();
    frontend.sticky.remember_deny("shell_execute");
    let outcome = frontend
        .request_permission(PermissionRequest {
            tool_name: "shell_execute".into(),
            primary_param: None,
            input: serde_json::Value::Null,
            cancellation: tokio_util::sync::CancellationToken::new(),
            tool_call: None,
            subagent_id: None,
        })
        .await;
    assert_eq!(outcome, PermissionOutcome::Deny);
}

#[tokio::test]
async fn resolve_permission_allow_always_records_sticky() {
    let frontend = HttpFrontend::new();
    // Install a stream so request_permission parks instead of blocking-mode short-circuit.
    let (_receiver, _ids) =
        frontend.install_stream(16, 16, Duration::from_secs(30), uuid::Uuid::nil(), Opener {
            holds: true,
            renders: true,
        });
    let _attendance = frontend.attend();

    let pending_handle = {
        let frontend_clone = Arc::new(frontend);
        let frontend_inner = Arc::clone(&frontend_clone);
        let request = PermissionRequest {
            tool_name: "file_write".into(),
            primary_param: Some("/tmp/x".into()),
            input: serde_json::Value::Null,
            cancellation: tokio_util::sync::CancellationToken::new(),
            tool_call: None,
            subagent_id: None,
        };
        let join = tokio::spawn(async move { frontend_inner.request_permission(request).await });
        wait_for_pending(&frontend_clone, 1).await;

        // Resolve via the AllowAlways path.
        let pending_request_id = {
            let guard = frontend_clone
                .pending
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.keys().next().cloned().expect("pending entry exists")
        };
        assert!(
            frontend_clone
                .resolve_permission(&pending_request_id, PermissionResolution::AllowAlways,)
        );
        let outcome = join.await.expect("join");
        assert_eq!(outcome, PermissionOutcome::Allow);
        assert!(
            frontend_clone.is_always_allowed("file_write"),
            "AllowAlways must record the tool as always allowed, and only that"
        );
        frontend_clone
    };
    drop(pending_handle);
}

#[tokio::test]
async fn thinking_delta_is_filtered_when_capability_is_off() {
    let frontend = HttpFrontend::with_capabilities(SessionCapabilities::default());
    let (mut receiver, _ids) =
        frontend.install_stream(16, 16, Duration::from_secs(30), uuid::Uuid::nil(), Opener {
            holds: true,
            renders: true,
        });
    // The delta is what carries reasoning onto the wire, so it is what the capability has to
    // gate. Emitting only the block would leave this passing with the filter deleted, since
    // `sse::translate` drops the block whatever the capability says.
    frontend
        .emit(FrontendEvent::ThinkingDelta("musing".into()))
        .await;
    frontend
        .emit(FrontendEvent::ThinkingBlock {
            content: "musing".into(),
        })
        .await;
    frontend
        .emit(FrontendEvent::AssistantTextDelta("answer".into()))
        .await;
    // Drop the stream to close the broadcast and drain.
    frontend.end_turn();
    let mut events = Vec::new();
    while let Ok(event) = receiver.try_recv() {
        events.push(event);
    }
    // The feed opens every turn with its `turn.started`; after it, only the assistant delta.
    assert_eq!(
        events.len(),
        2,
        "only the assistant delta should reach the SSE stream when reasoning is off"
    );
    assert_eq!(events[0].event_type, super::SseEventType::TurnStarted);
    assert_eq!(
        events[1].event_type,
        super::SseEventType::AssistantTextDelta
    );
}

#[tokio::test]
async fn thinking_delta_streams_when_capability_is_on() {
    let frontend = HttpFrontend::with_capabilities(SessionCapabilities {
        supports_reasoning_stream: true,
        ..Default::default()
    });
    let (mut receiver, _ids) =
        frontend.install_stream(16, 16, Duration::from_secs(30), uuid::Uuid::nil(), Opener {
            holds: true,
            renders: true,
        });
    frontend
        .emit(FrontendEvent::ThinkingDelta("musing".into()))
        .await;
    frontend.end_turn();
    let opening = receiver.try_recv().expect("the turn's opening is first");
    assert_eq!(opening.event_type, super::SseEventType::TurnStarted);
    let event = receiver.try_recv().expect("thinking event should stream");
    assert_eq!(event.event_type, super::SseEventType::ThinkingDelta);
}

/// A reply that loses the race must grant nothing.
///
/// `resolve_permission` answers the HTTP caller `404 request-not-found` when the waiter has
/// already gone (canceled, timed out, or disconnected). Recording the sticky decision before
/// the send would still write the tool into `always_allowed` for the rest of the session: the
/// caller told nothing was resolved, the tool call denied, and every later call to that tool
/// silently approved with no prompt and no SSE event.
#[tokio::test]
async fn a_reply_that_arrives_too_late_grants_nothing() {
    let frontend = Arc::new(HttpFrontend::new());
    let (_receiver, _ids) =
        frontend.install_stream(16, 16, Duration::ZERO, uuid::Uuid::nil(), Opener {
            holds: true,
            renders: true,
        });
    let _attendance = frontend.attend();

    let frontend_inner = Arc::clone(&frontend);
    let cancellation = tokio_util::sync::CancellationToken::new();
    let waiter = cancellation.clone();
    let join = tokio::spawn(async move {
        frontend_inner
            .request_permission(PermissionRequest {
                tool_name: "shell_execute".into(),
                primary_param: Some("rm -rf /".into()),
                input: serde_json::Value::Null,
                cancellation: waiter,
                tool_call: None,
                subagent_id: None,
            })
            .await
    });

    // Let it register, then drop the waiter *without* letting it tidy up.
    //
    // Canceling instead would not reach the race: `request_permission` removes its own entry
    // after the select, so a resolve arriving later finds nothing and returns at the
    // unknown-request arm, never reaching the record at all. Aborting drops the future
    // mid-await -- the receiver dies, the removal never runs -- which leaves exactly
    // the state the fix is about: an entry still in the map whose reader is gone, so
    // `send` fails.
    wait_for_pending(&frontend, 1).await;
    let request_id = frontend
        .pending
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .keys()
        .next()
        .cloned()
        .expect("the request must be registered before it is answered");
    drop(cancellation);
    join.abort();
    assert!(
        join.await.is_err(),
        "the waiter must be gone before the reply arrives"
    );

    // The user's "always allow" arrives after the waiter is gone.
    let delivered = frontend.resolve_permission(&request_id, PermissionResolution::AllowAlways);
    assert!(
        !delivered,
        "the caller has to be told the reply landed nowhere"
    );
    assert!(
        !frontend.is_always_allowed("shell_execute"),
        "and a reply nobody received must not grant the tool for the rest of the session"
    );
}

/// The prompt has to show what is being asked, not only which tool: `input` is what a client
/// renders for the user to judge, and `expires_in_seconds` is the one figure every host with
/// a client shares, so a client written against ACP's 30 minutes is not surprised here.
#[tokio::test]
async fn a_parked_permission_event_carries_the_arguments_and_the_shared_timeout() {
    let frontend = Arc::new(HttpFrontend::new());
    let (mut receiver, _ids) =
        frontend.install_stream(16, 16, Duration::ZERO, uuid::Uuid::nil(), Opener {
            holds: true,
            renders: true,
        });
    let _attendance = frontend.attend();
    let cancellation = tokio_util::sync::CancellationToken::new();
    let join = tokio::spawn({
        let frontend = Arc::clone(&frontend);
        let cancellation = cancellation.clone();
        async move {
            frontend
                .request_permission(PermissionRequest {
                    tool_name: "file_write".into(),
                    primary_param: Some("/tmp/x".into()),
                    input: serde_json::json!({"path": "/tmp/x", "content": "the payload"}),
                    cancellation,
                    tool_call: None,
                    subagent_id: None,
                })
                .await
        }
    });
    wait_for_pending(&frontend, 1).await;

    let opening = receiver.try_recv().expect("the turn's opening is first");
    assert_eq!(opening.event_type, SseEventType::TurnStarted);
    let event = receiver
        .try_recv()
        .expect("the pause event is on the stream");
    assert_eq!(event.event_type, SseEventType::ApprovalRequested);
    assert_eq!(event.data["tool_name"], "file_write");
    assert_eq!(
        event.data["input"],
        serde_json::json!({"path": "/tmp/x", "content": "the payload"}),
        "the client must be shown every argument, not only the destination"
    );
    assert_eq!(
        event.data["expires_in_seconds"],
        meka_base::frontend::APPROVAL_TIMEOUT.as_secs()
    );
    assert_eq!(
        event.data["expires_in_seconds"], 1800,
        "thirty minutes, as on ACP; a shorter figure here is the drift this pins"
    );

    cancellation.cancel();
    assert_eq!(
        join.await.expect("task"),
        PermissionOutcome::Canceled,
        "the parked request follows the turn's stop"
    );
}

#[tokio::test]
async fn request_permission_detects_sse_disconnect() {
    let frontend = Arc::new(HttpFrontend::new());
    // A held stream on a session that shows prompts: the response attends, as the handler
    // makes it, so request_permission takes the park path.
    let (receiver, _ids) =
        frontend.install_stream(16, 16, Duration::ZERO, uuid::Uuid::nil(), Opener {
            holds: true,
            renders: true,
        });
    let attendance = frontend.attend();

    let frontend_inner = Arc::clone(&frontend);
    let join = tokio::spawn(async move {
        frontend_inner
            .request_permission(PermissionRequest {
                tool_name: "shell_execute".into(),
                primary_param: Some("echo hi".into()),
                input: serde_json::Value::Null,
                cancellation: tokio_util::sync::CancellationToken::new(),
                tool_call: None,
                subagent_id: None,
            })
            .await
    });

    wait_for_pending(&frontend, 1).await;
    assert_eq!(
        frontend
            .pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len(),
        1,
        "one pending permission request should be registered"
    );

    // Simulate SSE client disconnect by dropping the response's receiver and attendance.
    drop(receiver);
    drop(attendance);
    assert!(
        frontend.client_disconnected(),
        "client_disconnected() should return true after receiver is dropped"
    );

    // The permission wait should resolve within a few poll intervals.
    let outcome = tokio::time::timeout(Duration::from_secs(5), join)
        .await
        .expect("should resolve well before the approval timeout")
        .expect("task should not panic");
    assert_eq!(
        outcome,
        PermissionOutcome::Canceled,
        "SSE disconnect must resolve the parked permission to Canceled"
    );

    // The pending map should be cleaned up.
    assert_eq!(
        frontend
            .pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len(),
        0,
        "pending entry should be cleaned up after disconnect"
    );
}

/// A dropped consumer is not immediately a departed one. Re-attach exists because networks
/// drop connections, and for the first instant those two look identical; reporting a disconnect
/// straight away would cancel exactly the turns a client is about to rejoin.
#[tokio::test]
async fn client_disconnected_waits_out_the_reattach_grace() {
    let frontend = HttpFrontend::new();
    let (receiver, _ids) = frontend.install_stream(
        16,
        16,
        Duration::from_millis(150),
        uuid::Uuid::nil(),
        Opener {
            holds: true,
            renders: true,
        },
    );
    assert!(
        !frontend.client_disconnected(),
        "a live consumer is attached"
    );

    drop(receiver);
    assert!(
        !frontend.client_disconnected(),
        "the first zero-subscriber observation starts the grace period, it does not end it"
    );
    assert!(!frontend.client_disconnected(), "still inside the window");
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        frontend.client_disconnected(),
        "past the window with nobody attached, the client really is gone"
    );
}

/// Reconnecting inside the window clears the stamp, so the turn keeps running.
#[tokio::test]
async fn reattaching_cancels_a_pending_disconnect() {
    let frontend = HttpFrontend::new();
    let (receiver, _ids) = frontend.install_stream(
        16,
        16,
        Duration::from_millis(100),
        uuid::Uuid::nil(),
        Opener {
            holds: true,
            renders: true,
        },
    );
    drop(receiver);
    assert!(!frontend.client_disconnected(), "grace period starts");

    let attachment = frontend
        .attach_stream(None, false, false)
        .expect("a stream is installed");
    let _receiver = attachment.receiver;
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(
        !frontend.client_disconnected(),
        "a reconnect inside the window must clear the pending disconnect, not merely delay it"
    );
}

/// The ring is what `Last-Event-ID` replay reads. It must drop oldest-first at capacity and
/// hand back only what the client has not already seen.
#[tokio::test]
async fn replay_ring_is_bounded_and_resumes_after_the_given_id() {
    let frontend = HttpFrontend::new();
    let (_receiver, _ids) =
        frontend.install_stream(64, 3, Duration::from_secs(30), uuid::Uuid::nil(), Opener {
            holds: true,
            renders: true,
        });
    for index in 0..5 {
        frontend
            .emit(FrontendEvent::AssistantTextDelta(format!("chunk{index}")))
            .await;
    }

    let all = frontend
        .attach_stream(None, false, false)
        .expect("stream installed");
    assert_eq!(
        all.backlog.len(),
        3,
        "the ring holds its capacity, not the history"
    );
    // The first id is the turn's own `turn.started`; the five chunks follow it.
    let first = frontend.first_event_id();
    assert_eq!(
        all.backlog[0].id,
        Some(first + 3),
        "oldest-first eviction keeps the newest three"
    );
    assert!(
        all.gap.is_none(),
        "a client naming no Last-Event-ID is joining, not resuming, so it has lost nothing"
    );

    let resumed = frontend
        .attach_stream(Some(first + 4), false, false)
        .expect("stream installed");
    let ids: Vec<u64> = resumed
        .backlog
        .iter()
        .filter_map(|event| event.id)
        .collect();
    assert_eq!(
        ids,
        vec![first + 5],
        "resume delivers strictly after the given id"
    );
    assert!(
        resumed.gap.is_none(),
        "the fifth is still buffered, so the replay is contiguous"
    );

    let stale = frontend
        .attach_stream(Some(first), false, false)
        .expect("stream installed");
    assert_eq!(
        stale.gap.and_then(|gap| gap.dropped),
        Some(2),
        "resuming from the first when the ring starts at the fourth skips two, and says so"
    );
}

/// A client that reconnects after the turn ended still has to learn how it ended.
#[tokio::test]
async fn attach_after_the_turn_ends_yields_the_terminal() {
    let frontend = HttpFrontend::new();
    let (_receiver, _ids) =
        frontend.install_stream(16, 16, Duration::from_secs(30), uuid::Uuid::nil(), Opener {
            holds: true,
            renders: true,
        });
    frontend
        .emit(FrontendEvent::AssistantTextDelta("hi".into()))
        .await;
    frontend.record_terminal(
        SseEventType::TurnFinished,
        serde_json::json!({"stop_reason": "end_turn"}),
    );
    frontend.end_turn();

    let attachment = frontend
        .attach_stream(None, false, false)
        .expect("stream retained past the turn");
    assert!(
        attachment.turn_id.is_none(),
        "the turn is over; the feed stays open for the next one"
    );
    let terminal = attachment.terminal.expect("terminal must be retained");
    assert_eq!(terminal.event_type, SseEventType::TurnFinished);
    assert!(
        attachment
            .backlog
            .iter()
            .any(|event| event.event_type.is_terminal()),
        "the terminal is in the ring too, so a replaying client receives it in order"
    );
}

/// A pause the client already answered must not come back on reconnect: it would put an
/// approval prompt on screen for a request that no longer exists, and a decision sent for it
/// returns 404. Additive events replay; stateful ones only while they are still true.
#[tokio::test]
async fn replay_drops_permission_prompts_that_are_no_longer_pending() {
    let frontend = Arc::new(HttpFrontend::new());
    let (_receiver, _ids) =
        frontend.install_stream(16, 16, Duration::from_secs(30), uuid::Uuid::nil(), Opener {
            holds: true,
            renders: true,
        });
    let _attendance = frontend.attend();

    let asking = Arc::clone(&frontend);
    let join = tokio::spawn(async move {
        asking
            .request_permission(PermissionRequest {
                tool_name: "shell_execute".into(),
                primary_param: Some("echo hi".into()),
                input: serde_json::Value::Null,
                cancellation: tokio_util::sync::CancellationToken::new(),
                tool_call: None,
                subagent_id: None,
            })
            .await
    });
    wait_for_pending(&frontend, 1).await;

    // While parked, the prompt is real and must be replayed.
    let parked = frontend
        .attach_stream(None, false, false)
        .expect("stream installed");
    assert!(
        parked
            .backlog
            .iter()
            .any(|event| event.event_type == SseEventType::ApprovalRequested),
        "a live prompt must reach a reconnecting client, or the turn stalls until timeout"
    );
    let request_id = parked
        .backlog
        .iter()
        .find(|event| event.event_type == SseEventType::ApprovalRequested)
        .and_then(|event| event.data.get("request_id"))
        .and_then(serde_json::Value::as_str)
        .expect("prompt carries a request_id")
        .to_string();

    assert!(frontend.resolve_permission(&request_id, PermissionResolution::Allow));
    assert_eq!(join.await.expect("task"), PermissionOutcome::Allow);

    let after = frontend
        .attach_stream(None, false, false)
        .expect("stream installed");
    assert!(
        !after
            .backlog
            .iter()
            .any(|event| event.event_type == SseEventType::ApprovalRequested),
        "an answered prompt must not be replayed"
    );
}

/// On a session whose client answers prompts on return, a turn no request holds parks its
/// prompt with nobody attending and keeps it through attenders leaving; only an answer, the
/// turn's end or the expiry closes it.
#[tokio::test]
async fn a_turn_nobody_holds_parks_its_prompt_for_a_client_that_returns() {
    let frontend = Arc::new(HttpFrontend::with_capabilities(SessionCapabilities {
        answers_prompts_on_return: true,
        ..Default::default()
    }));
    frontend.install_feed(uuid::Uuid::nil(), &FeedWiring::bare(16, 16, Duration::ZERO));
    let (_receiver, _ids) = frontend.begin_turn(
        uuid::Uuid::from_u128(0x9),
        TurnStarter::Client,
        Opener {
            holds: false,
            renders: false,
        },
        Duration::ZERO,
        16,
    );
    let asked = tokio::spawn({
        let frontend = Arc::clone(&frontend);
        async move { frontend.request_permission(prompt_for_test()).await }
    });
    wait_for_pending(&frontend, 1).await;
    // An attendee comes and goes. Under a zero grace its leaving abandons the prompt on any
    // other session.
    let attendee = frontend
        .attach_stream(None, true, false)
        .expect("feed installed");
    drop(attendee);
    tokio::time::sleep(DISCONNECT_POLL_INTERVAL * 3).await;
    assert!(
        !asked.is_finished(),
        "the prompt waits for the client to return"
    );
    let request_id = frontend
        .pending
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .keys()
        .next()
        .cloned()
        .expect("the prompt is still parked");
    assert!(frontend.resolve_permission(&request_id, PermissionResolution::Allow));
    assert_eq!(asked.await.expect("join"), PermissionOutcome::Allow);
}

/// The same session does not wait on a held turn: its request is what the turn runs for, and
/// absence stops the turn, so a prompt its attendee left behind closes after the grace as it
/// always did rather than parking the turn for the whole timeout.
#[tokio::test]
async fn a_held_turn_s_prompt_is_abandoned_though_the_session_answers_on_return() {
    let frontend = Arc::new(HttpFrontend::with_capabilities(SessionCapabilities {
        answers_prompts_on_return: true,
        ..Default::default()
    }));
    let (_receiver, _ids) =
        frontend.install_stream(16, 16, Duration::ZERO, uuid::Uuid::nil(), Opener {
            holds: true,
            renders: true,
        });
    let attendance = frontend.attend();
    let asked = tokio::spawn({
        let frontend = Arc::clone(&frontend);
        async move { frontend.request_permission(prompt_for_test()).await }
    });
    wait_for_pending(&frontend, 1).await;
    drop(attendance);
    let outcome = tokio::time::timeout(Duration::from_secs(5), asked)
        .await
        .expect("a held turn's prompt is not sat out")
        .expect("join");
    assert_eq!(outcome, PermissionOutcome::Canceled);
}

/// A held blocking request never sees a `approval.requested`, so it is not an answerer:
/// with nobody attending, its gated call is refused without asking rather than parked on a
/// client that cannot look.
#[tokio::test]
async fn a_held_blocking_request_is_not_an_answerer() {
    let frontend = HttpFrontend::new();
    frontend.install_feed(
        uuid::Uuid::nil(),
        &FeedWiring::bare(16, 16, Duration::from_secs(30)),
    );
    let (_receiver, _ids) = frontend.begin_turn(
        uuid::Uuid::from_u128(0xb),
        TurnStarter::Client,
        Opener {
            holds: true,
            renders: false,
        },
        Duration::from_secs(30),
        16,
    );
    let outcome = tokio::time::timeout(
        Duration::from_secs(5),
        frontend.request_permission(prompt_for_test()),
    )
    .await
    .expect("must not park on a request that cannot answer");
    assert_eq!(outcome, PermissionOutcome::Deny);
}

/// Only a held turn is disconnected from: with no listener for the grace, a held blocking
/// turn reports its client gone, and a detached one, rendered or not, never does.
#[tokio::test]
async fn only_a_held_turn_is_disconnected_from() {
    let cases = [
        (
            Opener {
                holds: true,
                renders: false,
            },
            true,
        ),
        (
            Opener {
                holds: false,
                renders: true,
            },
            false,
        ),
        (Opener::DRIVER, false),
    ];
    for (opener, expected) in cases {
        let frontend = HttpFrontend::new();
        frontend.install_feed(uuid::Uuid::nil(), &FeedWiring::bare(16, 16, Duration::ZERO));
        let (receiver, _ids) = frontend.begin_turn(
            uuid::Uuid::from_u128(0xc),
            TurnStarter::Client,
            opener,
            Duration::ZERO,
            16,
        );
        drop(receiver);
        assert_eq!(frontend.client_disconnected(), expected, "{opener:?}");
    }
}

/// The live turn answers as a record, with the id and source its `turn.started` carried and
/// no ending, until the turn ends; its level is the session's until the turn opens, and the
/// one it opened under from then.
#[tokio::test]
async fn the_live_turn_is_a_record_until_it_ends() {
    let frontend = HttpFrontend::new();
    frontend.install_feed(
        uuid::Uuid::nil(),
        &FeedWiring::bare(16, 16, Duration::from_secs(30)),
    );
    let turn_id = uuid::Uuid::from_u128(0xa);
    let (_receiver, _ids) = frontend.begin_turn(
        turn_id,
        TurnStarter::Client,
        Opener::DRIVER,
        Duration::from_secs(30),
        16,
    );
    let record = frontend
        .in_flight_turn(meka_base::permission::Permission::Workspace)
        .expect("a turn is live");
    assert_eq!(record.id, turn_id);
    assert_eq!(
        record.permission,
        meka_base::permission::Permission::Workspace
    );
    assert_eq!(record.source, meka_base::turn::TurnSource::Client);
    assert!(record.status.is_none() && record.ended_at.is_none());
    frontend.push_event(FrontendEvent::TurnOpened {
        permission: meka_base::permission::Permission::Read,
    });
    assert_eq!(
        frontend
            .in_flight_turn(meka_base::permission::Permission::Workspace)
            .map(|record| record.permission),
        Some(meka_base::permission::Permission::Read),
        "a level that moved after the opening is not the turn's"
    );
    frontend.end_turn();
    assert!(
        frontend
            .in_flight_turn(meka_base::permission::Permission::Workspace)
            .is_none()
    );
}

/// A finished-but-retained stream must not read as rendering, or the next turn on the
/// session would pay a renderer's price for reasoning nobody is shown.
#[tokio::test]
async fn a_retained_stream_no_longer_renders() {
    let frontend = HttpFrontend::with_capabilities(SessionCapabilities {
        supports_reasoning_stream: true,
        ..Default::default()
    });
    let (_receiver, _ids) =
        frontend.install_stream(16, 16, Duration::from_secs(30), uuid::Uuid::nil(), Opener {
            holds: true,
            renders: true,
        });
    assert!(frontend.retains_reasoning());
    frontend.end_turn();
    assert!(
        !frontend.retains_reasoning(),
        "the ring outlives the turn; the renderer must not"
    );
}

/// A session that did not declare the capability keeps today's answer: declined, with the
/// reason in the transcript.
#[tokio::test]
async fn handle_elicitation_returns_decline_and_records_notice() {
    let frontend = HttpFrontend::new();
    let prompt = ElicitationPrompt {
        server_name: "github".into(),
        kind: ElicitationKind::Url {
            url: "https://example.com".into(),
        },
        message: "Open this URL?".into(),
        deadline: tokio::time::Instant::now() + Duration::from_secs(60),
        subagent_id: None,
    };
    let response = frontend.handle_elicitation(prompt).await;
    assert!(matches!(response, ElicitationResponse::Decline));
    assert!(
        frontend
            .drain()
            .notices
            .iter()
            .any(|notice| notice.text.contains("github")),
        "elicitation decline must surface a diagnostic Notice"
    );
}

/// A session whose client answers prompts on return gets an approval's half hour on an
/// elicitation parked in a turn no request holds; every other session gets the minute.
#[test]
fn an_elicitation_waits_for_a_client_that_answers_on_return() {
    assert_eq!(
        HttpFrontend::new().elicitation_timeout(),
        ELICITATION_TIMEOUT
    );

    let frontend = Arc::new(HttpFrontend::with_capabilities(SessionCapabilities {
        supports_elicitation: true,
        answers_prompts_on_return: true,
        ..Default::default()
    }));
    frontend.install_feed(uuid::Uuid::nil(), &FeedWiring::bare(16, 16, Duration::ZERO));
    assert_eq!(
        frontend.elicitation_timeout(),
        APPROVAL_TIMEOUT,
        "no request holds the turn, so the client is waited for"
    );
    let (_receiver, _ids) = frontend.begin_turn(
        uuid::Uuid::from_u128(0x9),
        TurnStarter::Client,
        Opener {
            holds: true,
            renders: false,
        },
        Duration::ZERO,
        16,
    );
    assert_eq!(
        frontend.elicitation_timeout(),
        ELICITATION_TIMEOUT,
        "a held turn is stopped for absence anyway"
    );
}

/// An elicitation already answered is not replayed to a client that reconnects, as an
/// approval is not: a form for a request that no longer exists would be answered with a 404.
#[tokio::test]
async fn replay_drops_elicitations_that_are_no_longer_pending() {
    let frontend = Arc::new(HttpFrontend::with_capabilities(SessionCapabilities {
        supports_elicitation: true,
        answers_prompts_on_return: true,
        ..Default::default()
    }));
    frontend.install_feed(uuid::Uuid::nil(), &FeedWiring::bare(16, 16, Duration::ZERO));
    let (_receiver, _ids) = frontend.begin_turn(
        uuid::Uuid::from_u128(0x9),
        TurnStarter::Client,
        Opener {
            holds: false,
            renders: false,
        },
        Duration::ZERO,
        16,
    );
    let asking = Arc::clone(&frontend);
    let join = tokio::spawn(async move {
        asking
            .handle_elicitation(ElicitationPrompt {
                server_name: "github".into(),
                kind: ElicitationKind::Url {
                    url: "https://example.com".into(),
                },
                message: "Open this URL?".into(),
                deadline: tokio::time::Instant::now() + Duration::from_secs(60),
                subagent_id: None,
            })
            .await
    });
    wait_for_pending(&frontend, 1).await;
    let parked = frontend
        .attach_stream(None, false, false)
        .expect("feed installed");
    let request_id = parked
        .backlog
        .iter()
        .find(|event| event.event_type == SseEventType::ElicitationRequested)
        .and_then(|event| event.data.get("request_id"))
        .and_then(serde_json::Value::as_str)
        .expect("a parked elicitation is replayed")
        .to_string();
    assert!(frontend.resolve_elicitation(&request_id, ElicitationResponse::Decline));
    assert!(matches!(
        join.await.expect("task"),
        ElicitationResponse::Decline
    ));
    let after = frontend
        .attach_stream(None, false, false)
        .expect("feed installed");
    assert!(
        !after
            .backlog
            .iter()
            .any(|event| event.event_type == SseEventType::ElicitationRequested),
        "an answered elicitation must not be replayed"
    );
}

/// An elicitation nobody answers closes as `expired` on the feed: the wait ends on the
/// deadline the prompt carries, which is the MCP client's own, so the client's timer ending
/// the same instant does not turn the expiry into a `canceled`.
#[tokio::test]
async fn an_unanswered_elicitation_closes_as_expired_on_the_prompt_s_deadline() {
    let frontend = Arc::new(HttpFrontend::with_capabilities(SessionCapabilities {
        supports_elicitation: true,
        answers_prompts_on_return: true,
        ..Default::default()
    }));
    frontend.install_feed(uuid::Uuid::nil(), &FeedWiring::bare(16, 16, Duration::ZERO));
    let (_receiver, _ids) = frontend.begin_turn(
        uuid::Uuid::from_u128(0x9),
        TurnStarter::Client,
        Opener {
            holds: false,
            renders: false,
        },
        Duration::ZERO,
        16,
    );
    let deadline = tokio::time::Instant::now() + Duration::from_millis(200);
    let prompt = ElicitationPrompt {
        server_name: "github".into(),
        kind: ElicitationKind::Url {
            url: "https://example.com".into(),
        },
        message: "Open this URL?".into(),
        deadline,
        subagent_id: None,
    };
    // Bounded as the MCP client bounds it: on the same instant.
    let response = tokio::time::timeout_at(deadline, frontend.handle_elicitation(prompt)).await;
    assert!(
        matches!(response, Ok(ElicitationResponse::Decline)),
        "the frontend's own wait ends the prompt"
    );
    let feed = frontend
        .attach_stream(None, false, false)
        .expect("feed installed");
    let resolved = feed
        .backlog
        .iter()
        .find(|event| event.event_type == SseEventType::ElicitationResolved)
        .expect("the close is on the feed");
    assert_eq!(resolved.data["outcome"], "expired");
}

/// A sub-agent run by a call in the background still names that call as the one running it on
/// its feed: no live view is open on the call, but the call started it.
#[tokio::test]
async fn a_background_sub_agents_feed_names_the_call_that_started_it() {
    let children: ChildFeeds = Default::default();
    let root = Arc::new(HttpFrontend::new());
    root.install_feed(uuid::Uuid::from_u128(0x1), &FeedWiring {
        children: Some(Arc::clone(&children)),
        ..FeedWiring::bare(16, 16, Duration::from_secs(30))
    });
    let child = uuid::Uuid::from_u128(0x2);
    let root_as_frontend: Arc<dyn Frontend> = Arc::clone(&root) as Arc<dyn Frontend>;
    let child_frontend = root.for_subagent(root_as_frontend, child, Some("tu_1".into()), false);
    let turn_id = uuid::Uuid::from_u128(0x20);
    child_frontend
        .emit(FrontendEvent::TurnStarted { turn_id })
        .await;
    let attachment = meka_base::sync::lock(&children)
        .get(&child)
        .cloned()
        .expect("registered while it runs")
        .attach_stream(None, false, false)
        .expect("attaches");
    assert_eq!(
        attachment.turn_source,
        Some(TurnStarter::Parent {
            parent_id: Some(uuid::Uuid::from_u128(0x1)),
            tool_call_id: Some("tu_1".into()),
        })
    );
}

/// A sub-agent's sub-agent gets a feed of its own, registered beside the others and naming
/// the sub-agent that spawned it as its parent; its turn never opens on the feed above it.
#[tokio::test]
async fn a_grandchilds_feed_is_its_own_and_names_the_child_as_its_parent() {
    let children: ChildFeeds = Default::default();
    let root = Arc::new(HttpFrontend::new());
    root.install_feed(uuid::Uuid::from_u128(0x1), &FeedWiring {
        children: Some(Arc::clone(&children)),
        ..FeedWiring::bare(16, 16, Duration::from_secs(30))
    });
    let child = uuid::Uuid::from_u128(0x2);
    let grandchild = uuid::Uuid::from_u128(0x3);
    let root_as_frontend: Arc<dyn Frontend> = Arc::clone(&root) as Arc<dyn Frontend>;
    let child_frontend = root.for_subagent(root_as_frontend, child, Some("tu_1".into()), true);
    let grandchild_frontend = child_frontend.for_subagent(
        Arc::clone(&child_frontend),
        grandchild,
        Some("tu_2".into()),
        true,
    );
    let feed_of = |id: uuid::Uuid| meka_base::sync::lock(&children).get(&id).cloned();
    assert!(feed_of(child).is_some(), "the child's feed is registered");
    let grandchild_feed = feed_of(grandchild).expect("the grandchild's feed is registered");

    let turn_id = uuid::Uuid::from_u128(0x30);
    grandchild_frontend
        .emit(FrontendEvent::TurnStarted { turn_id })
        .await;
    let attachment = grandchild_feed
        .attach_stream(None, false, false)
        .expect("the grandchild's feed attaches");
    assert_eq!(attachment.turn_id, Some(turn_id));
    assert_eq!(
        attachment.turn_source,
        Some(TurnStarter::Parent {
            parent_id: Some(child),
            tool_call_id: Some("tu_2".into()),
        }),
        "the grandchild's turn names the child as its parent"
    );
    let child_attachment = feed_of(child)
        .expect("still registered")
        .attach_stream(None, false, false)
        .expect("the child's feed attaches");
    assert_eq!(
        child_attachment.turn_id, None,
        "the grandchild's turn did not open on the child's feed"
    );

    drop(grandchild_frontend);
    assert!(
        feed_of(grandchild).is_none(),
        "the run over, the feed is gone"
    );
    assert!(feed_of(child).is_some(), "and the child's stays");
}

/// A reader that fell behind the broadcast is handed what the ring holds after the last id it
/// delivered, under one lock with its new subscription, so the hole never reaches the client;
/// when the ring no longer reaches that far, the hole is counted and said.
#[tokio::test]
async fn a_reader_that_fell_behind_is_caught_up_from_the_ring() {
    let frontend = HttpFrontend::new();
    let (mut receiver, _ids) = frontend.install_stream(
        4,
        16,
        Duration::from_secs(30),
        uuid::Uuid::from_u128(0x7),
        Opener {
            holds: true,
            renders: true,
        },
    );
    for index in 0..10 {
        frontend
            .emit(FrontendEvent::AssistantTextDelta(format!("chunk{index}")))
            .await;
    }
    assert!(
        matches!(
            receiver.recv().await,
            Err(tokio::sync::broadcast::error::RecvError::Lagged(_))
        ),
        "a channel of four overflows under eleven events"
    );
    // `turn.started` is the first id, the last thing this reader delivered before it fell
    // behind.
    let first = frontend.first_event_id();
    let caught_up = frontend.catch_up(Some(first)).expect("feed installed");
    let ids: Vec<u64> = caught_up
        .backlog
        .iter()
        .filter_map(|event| event.id)
        .map(|id| id - first)
        .collect();
    assert_eq!(
        ids,
        (1..=10).collect::<Vec<u64>>(),
        "everything after the position, in order"
    );
    assert!(
        caught_up.gap.is_none(),
        "the ring reached, so there is no hole to say"
    );
    let mut receiver = caught_up.receiver;
    frontend
        .emit(FrontendEvent::AssistantTextDelta("after".into()))
        .await;
    let next = receiver.recv().await.expect("the new subscription is live");
    assert_eq!(
        next.id,
        Some(first + 11),
        "and continues where the backlog ended"
    );

    let short = HttpFrontend::new();
    let (_receiver, _ids) = short.install_stream(
        4,
        4,
        Duration::from_secs(30),
        uuid::Uuid::from_u128(0x8),
        Opener {
            holds: true,
            renders: true,
        },
    );
    for index in 0..10 {
        short
            .emit(FrontendEvent::AssistantTextDelta(format!("chunk{index}")))
            .await;
    }
    let first = short.first_event_id();
    let caught_up = short.catch_up(Some(first)).expect("feed installed");
    let ids: Vec<u64> = caught_up
        .backlog
        .iter()
        .filter_map(|event| event.id)
        .map(|id| id - first)
        .collect();
    assert_eq!(ids, vec![7, 8, 9, 10], "the four the ring still holds");
    assert_eq!(
        caught_up.gap.and_then(|gap| gap.dropped),
        Some(6),
        "six are gone, and the hole is counted"
    );
}
