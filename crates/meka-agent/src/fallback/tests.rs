use std::{sync::Arc, time::Duration};

use meka_base::conversation::{Conversation, StopReason};
use meka_provider::{
    ProviderRegistry,
    mock::{MockEvent, MockProvider, MockStopReason},
};
use meka_store::Store;
use tokio_util::sync::CancellationToken;

use super::*;
use crate::{TurnCancellation, TurnInput, TurnOutcome, testing::build_test_agent_on};

/// A profile `main` with `backup` as its one fallback, each on a scripted provider of its own.
struct Family {
    agent: Agent,
    store: Store,
    session: uuid::Uuid,
    providers: Arc<ProviderRegistry>,
    recorder: Arc<meka_base::ports::testing::Recorder>,
    main: Arc<MockProvider>,
    backup: Arc<MockProvider>,
}

async fn family(main_rounds: Vec<Vec<MockEvent>>, backup_rounds: Vec<Vec<MockEvent>>) -> Family {
    family_over(
        MockProvider::from_rounds(main_rounds),
        MockProvider::from_rounds(backup_rounds),
    )
    .await
}

async fn family_over(main: MockProvider, backup: MockProvider) -> Family {
    family_over_with(main, backup, meka_base::config::ProfileConfig::default()).await
}

/// [`family_over`] with `backup` stating the window and the output cap `stated` does.
async fn family_over_with(
    main: MockProvider,
    backup: MockProvider,
    stated: meka_base::config::ProfileConfig,
) -> Family {
    let store = Store::for_test().await;
    let account = |name: &str| {
        (name.to_string(), meka_base::config::AccountConfig {
            backend: "anthropic-messages".to_string(),
            ..Default::default()
        })
    };
    let profile = |name: &str, fallbacks: Vec<&str>| {
        (name.to_string(), meka_base::config::ProfileConfig {
            account: name.to_string(),
            model: Some("m".to_string()),
            fallbacks: fallbacks.into_iter().map(str::to_string).collect(),
            ..Default::default()
        })
    };
    let (name, backup_profile) = profile("backup", vec![]);
    let backup_profile = (name, meka_base::config::ProfileConfig {
        context_window: stated.context_window,
        max_output_tokens: stated.max_output_tokens,
        ..backup_profile
    });
    let providers = Arc::new(ProviderRegistry::for_test_over(
        [account("main"), account("backup")].into_iter().collect(),
        [profile("main", vec!["backup"]), backup_profile]
            .into_iter()
            .collect(),
        store.token_store(),
    ));
    let main = Arc::new(main);
    let backup = Arc::new(backup);
    providers.install_scripted_for(
        "main",
        Arc::clone(&main) as Arc<dyn meka_provider::Provider>,
    );
    providers.install_scripted_for(
        "backup",
        Arc::clone(&backup) as Arc<dyn meka_provider::Provider>,
    );
    let resolved = resolved_profile(&providers, "main".to_string())
        .await
        .expect("main resolves");
    let recorder = Arc::new(meka_base::ports::testing::Recorder::new());
    let agent = build_test_agent_on(
        meka_tools::session::SessionMaterials {
            providers: Arc::clone(&providers),
            ..meka_tools::session::SessionMaterials::for_test(store.clone())
        },
        resolved,
        recorder.clone(),
        recorder.clone(),
        meka_tools::ToolRegistry::for_test(Vec::new()),
    );
    let session = store
        .create_session(None, "main".to_string())
        .await
        .expect("create session");
    agent.cells().session_id.set(session);
    Family {
        agent,
        store,
        session,
        providers,
        recorder,
        main,
        backup,
    }
}

fn answer(text: &str) -> Vec<MockEvent> {
    vec![
        MockEvent::Text {
            text: text.to_string(),
        },
        MockEvent::MessageEnd {
            stop_reason: MockStopReason::EndTurn,
        },
    ]
}

fn exhausted() -> Vec<MockEvent> {
    vec![MockEvent::FailExhausted {
        message: "insufficient_quota".to_string(),
        resets_after_secs: Some(600),
    }]
}

fn overloaded() -> Vec<MockEvent> {
    vec![MockEvent::FailRetryable {
        message: "529 overloaded".to_string(),
        retry_after_secs: None,
    }]
}

async fn run(family: &Family) -> Result<TurnOutcome> {
    let mut messages = Conversation::new();
    family
        .agent
        .run_turn(
            &mut messages,
            TurnInput::from_parts("hello".to_string(), Vec::new()).expect("a prompt"),
            TurnCancellation::new(),
        )
        .await
}

async fn last_turn_profile(family: &Family) -> Option<String> {
    family
        .store
        .turn_store()
        .load_turns_for_test(family.session)
        .await
        .expect("turns")
        .last()
        .expect("a turn")
        .profile
        .clone()
}

fn notices(family: &Family) -> Vec<String> {
    family
        .recorder
        .events()
        .into_iter()
        .filter_map(|event| match event {
            EngineEvent::Notice(notice) => Some(notice.text),
            _ => None,
        })
        .collect()
}

/// A quota rejection is never retried in place: the turn continues on the fallback, the row
/// says so, the notice says so, and the session is back on its own profile afterwards.
#[tokio::test]
async fn a_turn_whose_profile_is_exhausted_continues_on_its_fallback() {
    let family = family(vec![exhausted()], vec![answer("from backup")]).await;
    let outcome = run(&family).await.expect("the fallback answers");
    assert_eq!(outcome, TurnOutcome::of(StopReason::EndTurn));
    assert_eq!(
        family.main.streams().len(),
        1,
        "one rejection, no retry in place"
    );
    assert_eq!(family.backup.streams().len(), 1);
    assert_eq!(last_turn_profile(&family).await.as_deref(), Some("backup"));
    assert_eq!(
        family.agent.profile(),
        "main",
        "the turn's end restores the named profile"
    );
    assert_eq!(family.agent.serving_fallback(), None);
    assert!(family.providers.is_unavailable("main"));
    assert!(!family.providers.is_unavailable("backup"));
    assert!(
        notices(&family)
            .iter()
            .any(|text| text == "Profile 'main' is unavailable; this turn runs on 'backup'."),
        "{:?}",
        notices(&family)
    );
}

/// A rejection for length on a fallback is judged against the fallback's own window and cap,
/// since its endpoint is what rejected the request, and names the fallback.
#[tokio::test]
async fn a_fallback_s_output_cap_is_judged_against_its_own_window() {
    let family = family_over_with(
        MockProvider::from_rounds(vec![exhausted()]),
        MockProvider::from_rounds(vec![vec![MockEvent::FailContextOverflow {
            message: "maximum context length is 200000 tokens".to_string(),
        }]]),
        meka_base::config::ProfileConfig {
            context_window: Some(200_000),
            max_output_tokens: Some(200_000),
            ..Default::default()
        },
    )
    .await;
    let error = run(&family)
        .await
        .expect_err("the fallback rejects the request");
    assert!(
        matches!(
            &error,
            MekaError::OutputCapTooLarge {
                profile,
                context_window: 200_000,
                ..
            } if profile == "backup"
        ),
        "{error:?}"
    );
}

/// A rejection of what a turn added, which the degrade tiers answer when nothing was switched.
fn rejected() -> Vec<MockEvent> {
    vec![MockEvent::FailInvalidRequest {
        message: "Invalid 'input[1].content': array too long.".to_string(),
    }]
}

/// Run a turn on `messages` asking `words` with `images`.
async fn ask(
    agent: &Agent,
    messages: &mut Conversation,
    words: &str,
    images: Vec<meka_base::image::ImageSource>,
) -> Result<TurnOutcome> {
    agent
        .run_turn(
            messages,
            TurnInput::from_parts(words.to_string(), images).expect("a prompt"),
            TurnCancellation::new(),
        )
        .await
}

/// Whether anything told the person to switch back.
fn told_to_switch_back(notices: &[String]) -> bool {
    notices
        .iter()
        .any(|text| text.contains("since switching from profile"))
}

/// A session's own profile coming back after a fallback served in its place is not a switch,
/// in the process the fallback served in or in the next, which reads what served the
/// conversation back from its replies: its rejection degrades what the turn added, and nobody
/// is told to switch back.
#[tokio::test]
async fn the_named_profile_coming_back_after_a_fallback_is_no_switch() {
    for next_process in [false, true] {
        let family = family(
            vec![
                answer("one"),
                exhausted(),
                rejected(),
                answer("without the image"),
            ],
            vec![answer("two")],
        )
        .await;
        let mut messages = Conversation::new();
        for words in ["one", "two"] {
            ask(&family.agent, &mut messages, words, Vec::new())
                .await
                .expect("answered");
        }
        assert_eq!(last_turn_profile(&family).await.as_deref(), Some("backup"));
        family.providers.mark_available("main");
        let next = build_test_agent_on(
            meka_tools::session::SessionMaterials {
                providers: Arc::clone(&family.providers),
                ..meka_tools::session::SessionMaterials::for_test(family.store.clone())
            },
            resolved_profile(&family.providers, "main".to_string())
                .await
                .expect("main resolves"),
            family.recorder.clone(),
            family.recorder.clone(),
            meka_tools::ToolRegistry::for_test(Vec::new()),
        );
        next.cells().session_id.set(family.session);
        let agent = if next_process {
            messages = Conversation::from_events(
                family
                    .store
                    .load_events(family.session)
                    .await
                    .expect("load events"),
            );
            &next
        } else {
            &family.agent
        };
        ask(agent, &mut messages, "look", vec![
            crate::tests::image_source(),
        ])
        .await
        .expect("the degraded retry answers");
        assert_eq!(
            family.main.streams().len(),
            4,
            "next process {next_process}"
        );
        assert!(
            !told_to_switch_back(&notices(&family)),
            "next process {next_process}: {:?}",
            notices(&family)
        );
    }
}

/// A fallback serving the first turn after a switch is not the profile switched to having
/// served it: that profile's own first request is still the first since the switch.
#[tokio::test]
async fn a_fallback_serving_after_a_switch_leaves_the_switch_ahead() {
    let family = family(
        vec![exhausted(), rejected(), answer("without the image")],
        vec![answer("one"), answer("two")],
    )
    .await;
    let resolve = |profile: &str| resolved_profile(&family.providers, profile.to_string());
    family
        .agent
        .set_provider(resolve("backup").await.expect("backup resolves"));
    let mut messages = Conversation::new();
    ask(&family.agent, &mut messages, "one", Vec::new())
        .await
        .expect("answered");
    family
        .agent
        .set_provider(resolve("main").await.expect("main resolves"));
    ask(&family.agent, &mut messages, "two", Vec::new())
        .await
        .expect("the fallback answers");
    assert_eq!(last_turn_profile(&family).await.as_deref(), Some("backup"));
    family.providers.mark_available("main");
    ask(&family.agent, &mut messages, "look", vec![
        crate::tests::image_source(),
    ])
    .await
    .expect_err("rejected");
    assert_eq!(family.main.streams().len(), 2, "no degraded retry");
    assert!(
        notices(&family).contains(&crate::recovery::switch_rejected_notice(
            "backup",
            crate::recovery::Refuser::Provider
        )),
        "{:?}",
        notices(&family)
    );
}

/// A rejection on a fallback is the operator's to handle, who tests the chain: nothing of the
/// turn is degraded, and nobody is told to switch back, since nobody switched.
#[tokio::test]
async fn a_rejection_a_fallback_serves_is_not_degraded_and_names_no_switch() {
    let family = family(vec![exhausted()], vec![
        rejected(),
        answer("without the image"),
    ])
    .await;
    let mut messages = Conversation::new();
    ask(&family.agent, &mut messages, "look", vec![
        crate::tests::image_source(),
    ])
    .await
    .expect_err("rejected");
    assert_eq!(family.backup.streams().len(), 1, "no degraded retry");
    assert!(
        !told_to_switch_back(&notices(&family)),
        "{:?}",
        notices(&family)
    );
}

/// A tool that exists to be carried or not.
struct Probe;

#[async_trait::async_trait]
impl meka_tools::Tool for Probe {
    fn definition(&self) -> meka_provider::ToolDefinition {
        meka_provider::ToolDefinition {
            name: "probe_inspect".to_string(),
            description: "probe".to_string(),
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
        _input: serde_json::Value,
        _context: meka_tools::ToolContext,
    ) -> Result<meka_tools::ToolOutput> {
        Ok(meka_tools::ToolOutput::text("probed".to_string(), false))
    }
}

/// A fallback onto a wire that rejects a tool the failed profile's wire carried sends what the
/// serving wire carries, not the request built for the profile that failed.
#[tokio::test]
async fn a_fallback_sends_the_tools_the_serving_wire_carries() {
    let family = family_over(
        MockProvider::from_rounds(vec![exhausted()]),
        MockProvider::from_rounds(vec![answer("from backup")]).rejecting("probe_inspect"),
    )
    .await;
    family
        .agent
        .tool_registry
        .register_for_test(Arc::new(Probe))
        .expect("register");
    family
        .agent
        .tool_registry
        .publish_profile_for_test(&family.agent.cells().profile);
    run(&family).await.expect("the fallback answers");
    let carried = |streams: Vec<meka_provider::mock::StreamRequest>| -> Vec<String> {
        streams
            .last()
            .expect("a request")
            .tools
            .iter()
            .map(|tool| tool.name.clone())
            .collect()
    };
    assert!(carried(family.main.streams()).contains(&"probe_inspect".to_string()));
    assert!(
        !carried(family.backup.streams()).contains(&"probe_inspect".to_string()),
        "the fallback was sent a tool its wire rejects"
    );
}

/// The round a fallback starts serving holds its calls to the loads the fallback's own delivery
/// counts, since its request is what the model answered. After a compaction a wire that appends
/// still declares the tool the conversation loaded, and a wire whose loaded schema sat in the
/// window has forgotten it: a fallback that appends runs the call its array declared though the
/// profile it stands in for would ask for a load, and one that forgot refuses the call though
/// the profile it stands in for counts the tool loaded. A session that streams and one that asks
/// for whole replies are held the same way.
#[tokio::test]
async fn the_round_a_fallback_serves_is_held_to_the_loads_its_own_delivery_counts() {
    use meka_base::conversation::{CompactionRecord, ContentBlock, Message};
    use meka_provider::DeferredToolDelivery::{self, Appended, Referenced};

    let served = |main: DeferredToolDelivery, backup: DeferredToolDelivery, streaming: bool| async move {
        let call = vec![
            MockEvent::ToolUseStart {
                id: "call-1".to_string(),
                name: "mcp__kv__fetch".to_string(),
            },
            MockEvent::ToolUseEnd {
                input: serde_json::json!({}),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::ToolUse,
            },
        ];
        let mut family = family_over(
            MockProvider::from_rounds(vec![exhausted()]).delivering(main),
            MockProvider::from_rounds(vec![call, answer("done")]).delivering(backup),
        )
        .await;
        family.agent.options.streaming = streaming;
        let registry = &family.agent.tool_registry;
        registry.register_load_tool_for_test();
        registry.register_deferred_fixture("mcp__kv__fetch");
        registry.publish_profile_for_test(&family.agent.cells().profile);

        let mut messages = Conversation::new();
        messages.append(Message::user("earlier"));
        messages.replace_for_compaction(
            Message::user("[summary]"),
            Vec::new(),
            std::iter::once("mcp__kv__fetch".to_string()).collect(),
            Default::default(),
            CompactionRecord::for_test(),
        );
        family
            .agent
            .run_turn(
                &mut messages,
                TurnInput::from_parts("fetch it".to_string(), Vec::new()).expect("a prompt"),
                TurnCancellation::new(),
            )
            .await
            .expect("the fallback answers");
        assert_eq!(
            family.backup.streams().len() + family.backup.completions().len(),
            2,
            "the fallback served"
        );
        messages
            .as_slice()
            .iter()
            .flat_map(|message| message.content.iter())
            .find_map(|block| match block {
                ContentBlock::ToolResult {
                    content, is_error, ..
                } => Some((ContentBlock::tool_result_text_content(content), *is_error)),
                _ => None,
            })
            .expect("the call's result")
    };

    for streaming in [true, false] {
        let (ran, failed) = served(Referenced, Appended, streaming).await;
        assert!(
            !failed,
            "streaming {streaming}: the fallback's array declared the tool: {ran}"
        );
        let (refused, failed) = served(Appended, Referenced, streaming).await;
        assert!(failed, "streaming {streaming}: {refused}");
        assert!(
            refused.contains("'mcp__kv__fetch'") && refused.contains("`tool_load` first"),
            "streaming {streaming}: {refused}"
        );
    }
}

/// While the named profile's breaker is open the next turn starts on the fallback without
/// asking it; once the breaker closes the named profile is back.
#[tokio::test]
async fn the_next_turn_starts_on_the_fallback_while_the_breaker_is_open() {
    let family = family(vec![exhausted(), answer("main again")], vec![
        answer("one"),
        answer("two"),
    ])
    .await;
    run(&family).await.expect("first turn");
    run(&family).await.expect("second turn");
    assert_eq!(
        family.main.streams().len(),
        1,
        "the open breaker spared the named profile"
    );
    assert_eq!(family.backup.streams().len(), 2);
    assert_eq!(last_turn_profile(&family).await.as_deref(), Some("backup"));
    assert_eq!(
        notices(&family).len(),
        2,
        "a turn started on a fallback says so as one that fell back does"
    );

    family.providers.mark_available("main");
    run(&family).await.expect("third turn");
    assert_eq!(family.main.streams().len(), 2);
    assert_eq!(last_turn_profile(&family).await, None);
}

/// With every breaker open the named profile is tried anyway, because something has to probe.
#[tokio::test]
async fn with_every_breaker_open_the_named_profile_is_tried() {
    let family = family(vec![answer("recovered")], vec![]).await;
    family
        .providers
        .mark_unavailable("main", Duration::from_secs(300));
    family
        .providers
        .mark_unavailable("backup", Duration::from_secs(300));
    run(&family).await.expect("the probe succeeds");
    assert_eq!(family.main.streams().len(), 1);
    assert!(family.backup.streams().is_empty());
    assert_eq!(last_turn_profile(&family).await, None);
    assert!(
        !family.providers.is_unavailable("main"),
        "an answer closes the breaker"
    );
}

/// The breaker decides where a turn starts and nothing more: a fallback marked by a transient
/// failure is still tried once the profile the turn started on refuses, so a turn fails only
/// once every profile in the chain has refused it.
#[tokio::test]
async fn a_marked_fallback_is_still_tried_once_the_turn_is_running() {
    let family = family(vec![exhausted()], vec![answer("from backup")]).await;
    family
        .providers
        .mark_unavailable("main", Duration::from_secs(3_600));
    family
        .providers
        .mark_unavailable("backup", Duration::from_secs(300));
    run(&family).await.expect("the marked fallback answers");
    assert_eq!(
        family.main.streams().len(),
        1,
        "with every breaker open the named profile is probed first"
    );
    assert_eq!(family.backup.streams().len(), 1);
    assert_eq!(last_turn_profile(&family).await.as_deref(), Some("backup"));
    assert!(
        !family.providers.is_unavailable("backup"),
        "its answer closed its breaker"
    );
    assert!(family.providers.is_unavailable("main"));
}

/// A turn that started past a marked profile wraps round to it when the rest of the chain
/// refuses, and asks each profile once: a chain that refuses everywhere fails rather than
/// going round again.
#[tokio::test]
async fn a_turn_wraps_to_the_profiles_its_start_skipped_and_asks_each_once() {
    let family = family(vec![answer("recovered")], vec![exhausted()]).await;
    family
        .providers
        .mark_unavailable("main", Duration::from_secs(300));
    run(&family)
        .await
        .expect("the named profile answers after the fallback failed");
    assert_eq!(
        family.backup.streams().len(),
        1,
        "the turn started on the fallback"
    );
    assert_eq!(family.main.streams().len(), 1);
    assert_eq!(
        last_turn_profile(&family).await,
        None,
        "the session's own profile served in the end"
    );

    let refusing = self::family(vec![exhausted()], vec![exhausted()]).await;
    refusing
        .providers
        .mark_unavailable("main", Duration::from_secs(300));
    run(&refusing).await.expect_err("every profile refused");
    assert_eq!(refusing.backup.streams().len(), 1);
    assert_eq!(
        refusing.main.streams().len(),
        1,
        "asked once, not round again"
    );
}

/// A spent retry budget falls back the same way, and the fallback gets a budget of its own.
#[tokio::test(start_paused = true)]
async fn a_spent_retry_budget_falls_back() {
    let family = family(vec![overloaded(), overloaded(), overloaded()], vec![
        overloaded(),
        answer("from backup"),
    ])
    .await;
    run(&family).await.expect("the fallback's retry answers");
    assert_eq!(
        family.main.streams().len(),
        3,
        "the initial attempt and both retries"
    );
    assert_eq!(
        family.backup.streams().len(),
        2,
        "a retry of its own on the fallback"
    );
    assert_eq!(last_turn_profile(&family).await.as_deref(), Some("backup"));
}

/// Output the user has already seen blocks a fallback as it blocks a retry.
#[tokio::test]
async fn output_already_shown_blocks_a_fallback() {
    let family = family(
        vec![vec![
            MockEvent::Text {
                text: "half an answer".to_string(),
            },
            MockEvent::FailRetryable {
                message: "connection reset".to_string(),
                retry_after_secs: None,
            },
        ]],
        vec![answer("never asked")],
    )
    .await;
    run(&family)
        .await
        .expect_err("the turn fails where the stream broke");
    assert!(family.backup.streams().is_empty());
    assert!(!family.providers.is_unavailable("main"));
    assert_eq!(last_turn_profile(&family).await, None);
}

/// A refusal another profile would repeat, such as a rejected credential, is not a fallback's
/// to answer.
#[tokio::test]
async fn an_error_another_profile_would_repeat_does_not_fall_back() {
    let family = family(
        vec![vec![MockEvent::Fail {
            message: "401 authentication_error".to_string(),
        }]],
        vec![answer("never asked")],
    )
    .await;
    run(&family).await.expect_err("the turn fails");
    assert!(family.backup.streams().is_empty());
    assert!(!family.providers.is_unavailable("main"));
    assert!(notices(&family).is_empty());
}

/// Every profile in the chain failed: the turn fails on the last one tried, the row names
/// it, and every breaker is open.
#[tokio::test]
async fn the_chain_exhausted_fails_the_turn_on_the_last_profile() {
    let family = family(vec![exhausted()], vec![exhausted()]).await;
    let error = run(&family).await.expect_err("nothing left to try");
    assert!(
        matches!(error, MekaError::ProviderExhausted { .. }),
        "{error}"
    );
    assert_eq!(last_turn_profile(&family).await.as_deref(), Some("backup"));
    assert!(family.providers.is_unavailable("main"));
    assert!(family.providers.is_unavailable("backup"));
    assert_eq!(family.agent.profile(), "main");
}

/// A provider that records whether each completion was asked to stream, and answers it empty.
#[derive(Default)]
struct StreamingRecorder(std::sync::Mutex<Vec<bool>>);

#[async_trait::async_trait]
impl meka_provider::Provider for StreamingRecorder {
    async fn complete(
        &self,
        request: CompletionRequest<'_>,
        _cancellation: CancellationToken,
    ) -> Result<meka_provider::Completion> {
        meka_base::sync::lock(&self.0).push(request.streaming);
        Ok(meka_provider::MessageAccumulator::new().finish())
    }

    async fn stream(
        &self,
        _request: CompletionRequest<'_>,
        _event_sender: tokio::sync::mpsc::Sender<meka_provider::StreamEvent>,
        _cancellation: CancellationToken,
    ) -> Result<()> {
        Ok(())
    }
}

/// A completion asks as the session's turns do: streamed when the session streams, whole when
/// it does not.
#[tokio::test]
async fn a_completion_asks_as_the_session_s_turns_do() {
    let recorder = Arc::new(StreamingRecorder::default());
    let (mut agent, _store) =
        crate::testing::agent_for_test(Arc::clone(&recorder) as Arc<dyn meka_provider::Provider>)
            .await;
    let token = CancellationToken::new();
    for streaming in [true, false] {
        agent.options.streaming = streaming;
        agent
            .complete_with_retry(
                "a test call",
                CompletionRequest::new("system", &[], &[]),
                None,
                &token,
                &token,
            )
            .await
            .expect("the recorder answers");
    }
    assert_eq!(*meka_base::sync::lock(&recorder.0), [true, false]);
}

/// The door of a request nobody watches falls back too, and the end of the turn it served, a
/// compaction run between turns being one, puts the named profile back.
#[tokio::test]
async fn a_completion_falls_back_and_the_end_of_its_turn_restores() {
    let family = family(vec![exhausted()], vec![answer("from backup")]).await;
    let token = CancellationToken::new();
    let request = CompletionRequest::new("system", &[], &[]);
    family
        .agent
        .complete_with_retry("a test call", request.clone(), None, &token, &token)
        .await
        .expect("the fallback completes");
    assert_eq!(family.agent.serving_fallback().as_deref(), Some("backup"));
    assert_eq!(family.main.completions().len(), 1);
    assert_eq!(family.backup.completions().len(), 1);

    *meka_base::sync::lock(&family.agent.current_turn) = Some(uuid::Uuid::new_v4());
    drop(super::super::turn::TurnScope {
        agent: &family.agent,
    });
    assert_eq!(family.agent.current_turn(), None);
    assert_eq!(family.agent.serving_fallback(), None);
    assert_eq!(family.agent.profile(), "main");
}

/// A repin while a fallback serves is the explicit act, and it wins: the fallback ends with
/// the move, and the turn's end has nothing to put back.
#[tokio::test]
async fn a_repin_while_a_fallback_serves_ends_the_fallback() {
    let family = family(vec![exhausted()], vec![answer("from backup")]).await;
    let token = CancellationToken::new();
    family
        .agent
        .complete_with_retry(
            "a test call",
            CompletionRequest::new("system", &[], &[]),
            None,
            &token,
            &token,
        )
        .await
        .expect("the fallback completes");
    assert_eq!(family.agent.serving_fallback().as_deref(), Some("backup"));

    let backup = resolved_profile(&family.providers, "backup".to_string())
        .await
        .expect("backup resolves");
    family.agent.set_provider(backup);
    assert_eq!(
        family.agent.serving_fallback(),
        None,
        "the pin is the session's own profile now"
    );
    family.agent.restore_named_profile();
    assert_eq!(
        family.agent.profile(),
        "backup",
        "the turn's end does not undo the pin"
    );
}
