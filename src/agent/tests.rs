use meka_base::{conversation::ToolResultContent, permission::SharedPermission};

use super::*;
use crate::provider::PublishedProfile;

/// The switch has to reach the collaborators that outlive a turn, not just the agent's own
/// fields: `agent_spawn` and `context_check` hold the published cell, and a provider cloned
/// when the session was assembled would go on billing the account the session had just left.
#[tokio::test]
async fn a_switch_reaches_everything_holding_the_published_binding() {
    let first: Arc<dyn Provider> =
        Arc::new(crate::provider::mock::MockProvider::from_rounds(Vec::new()));
    let (agent, _store) = agent_for_test(Arc::clone(&first)).await;
    // The agent's own cell, which is what `agent_spawn` and `context_check` hold.
    agent.set_provider(ResolvedProfile {
        provider: Arc::clone(&first),
        profile: "alpha".to_string(),
        context_window: 32_000,
        vision: true,
        max_output_tokens: None,
    });
    let published = agent.cells.profile.clone();
    let gauge = published.window();
    assert_eq!(published.current().profile, "alpha");
    assert_eq!(gauge.load(std::sync::atomic::Ordering::Acquire), 32_000);

    let second: Arc<dyn Provider> =
        Arc::new(crate::provider::mock::MockProvider::from_rounds(Vec::new()));
    agent.set_provider(ResolvedProfile {
        provider: Arc::clone(&second),
        profile: "beta".to_string(),
        context_window: 500_000,
        vision: false,
        max_output_tokens: None,
    });

    assert_eq!(published.current().profile, "beta");
    assert!(Arc::ptr_eq(&published.current().provider, &second));
    assert_eq!(gauge.load(std::sync::atomic::Ordering::Acquire), 500_000);
    assert_eq!(agent.profile(), "beta");
    assert_eq!(agent.context_window(), 500_000);
}

/// [`agent_for_test`] against a store on disk, for a test that has to break it from outside.
pub(super) async fn agent_at_for_test(
    provider: Arc<dyn Provider>,
    path: &std::path::Path,
) -> (Agent, Store) {
    let store = Store::open(path, &Default::default(), meka_base::clock::Clock::system())
        .await
        .expect("open");
    (
        build_test_agent(provider, crate::tools::ToolRegistry::new(), &store),
        store,
    )
}

pub(super) async fn agent_for_test(provider: Arc<dyn Provider>) -> (Agent, Store) {
    agent_with_registry_for_test(provider, crate::tools::ToolRegistry::new()).await
}

/// A round the store failed to save is in memory alone; before a rewind counts on either
/// view, the conversation is brought back to the store's, so the count cuts both in one place.
#[tokio::test]
async fn a_conversation_ahead_of_the_store_is_brought_back_to_it() {
    use meka_base::conversation::{Conversation, Event, Message};
    let provider: Arc<dyn Provider> =
        Arc::new(crate::provider::mock::MockProvider::from_rounds(Vec::new()));
    let (agent, store) = agent_for_test(provider).await;
    let id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create");
    let saved = [
        Message::user("one?"),
        Message::assistant_text("One."),
        Message::user("two?"),
    ];
    for message in &saved {
        store
            .save_event(id, &Event::Append(message.clone()), None)
            .await
            .expect("save");
    }
    let mut conversation =
        Conversation::from_events(saved.iter().cloned().map(Event::Append).collect());
    assert!(
        !agent
            .match_the_store(id, &mut conversation)
            .await
            .expect("read"),
        "the views are one"
    );
    conversation.append(Message::assistant_text("Two, never saved."));
    assert!(
        agent
            .match_the_store(id, &mut conversation)
            .await
            .expect("read")
    );
    assert_eq!(conversation.as_slice(), &saved);

    // A failed save that left the two one length apart in content only, as a repair whose save
    // failed does, cuts both in one place: memory keeps what it sends, and the check is spent.
    let mut rewritten = Conversation::from_events(vec![
        Event::Append(Message::user("one?")),
        Event::Append(Message::assistant_text("One, rewritten.")),
        Event::Append(Message::user("two?")),
    ]);
    let noted: Result<()> = agent.note_save(Err(MekaError::Database("full".to_string())));
    assert!(noted.is_err() && agent.is_store_behind());
    assert!(
        !agent
            .match_the_store_after_a_failed_save(id, &mut rewritten)
            .await
            .expect("read")
    );
    assert_eq!(
        rewritten.as_slice().get(1),
        Some(&Message::assistant_text("One, rewritten."))
    );
    assert!(!agent.is_store_behind(), "the check is spent");
}

/// A rewind of a conversation ahead of its store cuts both in one place, whichever way it is
/// counted: memory is matched to the store first, and the cut is saved.
#[tokio::test]
async fn a_rewind_of_a_conversation_ahead_of_its_store_cuts_both_in_one_place() {
    use meka_base::conversation::{Conversation, Event, Message};
    let provider: Arc<dyn Provider> =
        Arc::new(crate::provider::mock::MockProvider::from_rounds(Vec::new()));
    let (agent, store) = agent_for_test(provider).await;
    for cut in [RewindCut::Turns(1), RewindCut::Messages(1)] {
        let id = store
            .create_session(None, "test-profile".to_string())
            .await
            .expect("create");
        let saved = [
            Message::user("one?"),
            Message::assistant_text("One."),
            Message::user("two?"),
        ];
        for message in &saved {
            store
                .save_event(id, &Event::Append(message.clone()), None)
                .await
                .expect("save");
        }
        let mut conversation =
            Conversation::from_events(saved.iter().cloned().map(Event::Append).collect());
        conversation.append(Message::assistant_text("Two, never saved."));
        let rewind = agent
            .rewind_resident(id, &mut conversation, cut)
            .await
            .expect("rewind");
        assert!(rewind.matched && rewind.event.is_some(), "{cut:?}");
        let stored = Conversation::from_events(store.load_view_events(id).await.expect("view"));
        assert_eq!(
            stored.as_slice(),
            &saved[..2],
            "{cut:?}: the store keeps the first turn"
        );
        assert_eq!(
            conversation.as_slice(),
            &saved[..2],
            "{cut:?}: and so does memory"
        );
    }
}

/// A rewind the store cannot take is put back in memory too: left there alone, the next resume
/// would bring back the turns the model was no longer shown.
#[tokio::test]
async fn a_rewind_the_store_cannot_take_is_undone_in_memory() {
    use meka_base::conversation::{Conversation, Event, Message};
    let temp = tempfile::tempdir().expect("tempdir");
    let path = temp.path().join("meka.db");
    let provider: Arc<dyn Provider> =
        Arc::new(crate::provider::mock::MockProvider::from_rounds(Vec::new()));
    let (agent, store) = agent_at_for_test(provider, &path).await;
    let id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create");
    let saved = [Message::user("one?"), Message::assistant_text("One.")];
    for message in &saved {
        store
            .save_event(id, &Event::Append(message.clone()), None)
            .await
            .expect("save");
    }
    let mut conversation =
        Conversation::from_events(saved.iter().cloned().map(Event::Append).collect());
    // The view reads before the write fails: only the write is refused.
    rusqlite::Connection::open(&path)
        .expect("second connection")
        .execute_batch(
            "CREATE TRIGGER refuse_writes BEFORE INSERT ON messages \
                 BEGIN SELECT RAISE(ABORT, 'full'); END;",
        )
        .expect("refuse writes");
    assert!(
        agent
            .rewind_resident(id, &mut conversation, RewindCut::Turns(1))
            .await
            .is_err()
    );
    assert_eq!(conversation.as_slice(), &saved, "memory keeps the turn");
}

/// The previous message and request ids name a reply the conversation still holds: a rewind
/// that takes every reply clears both, as a first request has neither, and one that leaves a
/// reply keeps them.
#[tokio::test]
async fn a_rewind_that_takes_every_reply_forgets_the_previous_ids() {
    use meka_base::conversation::{Conversation, Event, Message};
    let provider: Arc<dyn Provider> =
        Arc::new(crate::provider::mock::MockProvider::from_rounds(Vec::new()));
    let (agent, store) = agent_for_test(provider).await;
    for (turns, kept) in [(1, true), (2, false)] {
        let id = store
            .create_session(None, "test-profile".to_string())
            .await
            .expect("create");
        let saved = [
            Message::user("one?"),
            Message::assistant_text("One."),
            Message::user("two?"),
            Message::assistant_text("Two."),
        ];
        for message in &saved {
            store
                .save_event(id, &Event::Append(message.clone()), None)
                .await
                .expect("save");
        }
        let mut conversation =
            Conversation::from_events(saved.iter().cloned().map(Event::Append).collect());
        *meka_base::sync::lock(&agent.previous_message) = Some("msg_01last".to_string());
        *meka_base::sync::lock(&agent.previous_request) = Some("req_011last".to_string());
        let rewind = agent
            .rewind_resident(id, &mut conversation, RewindCut::Turns(turns))
            .await
            .expect("rewind");
        assert!(rewind.event.is_some(), "{turns} turn(s)");
        let expected = |id: &str| kept.then(|| id.to_string());
        assert_eq!(
            *meka_base::sync::lock(&agent.previous_message),
            expected("msg_01last"),
            "{turns} turn(s)"
        );
        assert_eq!(
            *meka_base::sync::lock(&agent.previous_request),
            expected("req_011last"),
            "{turns} turn(s)"
        );
    }
}

/// The number three separate sites divide by, pinned exactly.
///
/// The tests that drive compaction all force it, so they prove the machinery runs and say
/// nothing about when it starts, and a wrong ceiling is silent either way: compact every
/// turn and lose history, or never compact and have the provider reject the turn.
#[tokio::test]
async fn the_auto_compaction_ceiling_is_the_configured_percent_of_the_window() {
    let provider: Arc<dyn Provider> =
        Arc::new(crate::provider::mock::MockProvider::from_rounds(Vec::new()));
    let (mut agent, _manager) = agent_for_test(provider).await;

    agent.options.auto_compact = true;
    agent.set_context_window_for_test(200_000);
    assert_eq!(
        agent.auto_compact_ceiling(),
        Some(160_000),
        "80% of 200k; a `*`/`/` slip here moves the trigger by orders of magnitude"
    );

    agent.set_context_window_for_test(1_000_000);
    assert_eq!(agent.auto_compact_ceiling(), Some(800_000));

    // The percent is the user's, not a constant the switch merely turns on.
    agent.options.context_ceiling_percent = 50;
    assert_eq!(agent.auto_compact_ceiling(), Some(500_000));
    agent.options.context_ceiling_percent = 80;

    // Not "a tiny window": a zero window means Meka does not know the size, and a threshold of
    // zero would compact on the very first turn, before there is anything to summarize.
    agent.set_context_window_for_test(0);
    assert_eq!(
        agent.auto_compact_ceiling(),
        None,
        "an unknown window must disable auto-compaction, not set the trigger to zero"
    );

    agent.set_context_window_for_test(200_000);
    agent.options.auto_compact = false;
    assert_eq!(
        agent.auto_compact_ceiling(),
        None,
        "the config switch must win over any window"
    );
}

/// A harness that can reach the emergency-compaction arm.
///
/// The default one cannot: it sets `auto_compact: false` and a zero window, and the guard
/// requires both, so a test driving `FailContextOverflow` through `agent_for_test` proves only
/// that the guard short-circuits.
pub(super) async fn agent_that_compacts_for_test(provider: Arc<dyn Provider>) -> (Agent, Store) {
    let (mut agent, store) =
        agent_with_registry_for_test(provider, crate::tools::ToolRegistry::new()).await;
    agent.options.auto_compact = true;
    agent.set_context_window_for_test(200_000);
    (agent, store)
}

pub(super) async fn agent_with_registry_for_test(
    provider: Arc<dyn Provider>,
    registry: crate::tools::ToolRegistry,
) -> (Agent, Store) {
    let store = Store::for_test().await;
    let agent = build_test_agent(provider, registry, &store);
    (agent, store)
}

/// The agent every test harness here builds, separated so one can hand it a different store.
pub(super) fn build_test_agent(
    provider: Arc<dyn Provider>,
    registry: crate::tools::ToolRegistry,
    store: &Store,
) -> Agent {
    build_test_agent_on(
        crate::session::SessionMaterials::for_test(store.clone()),
        ResolvedProfile {
            provider,
            profile: "test-profile".to_string(),
            context_window: 0,
            vision: true,
            max_output_tokens: None,
        },
        Arc::new(meka_base::frontend::SilentFrontend),
        registry,
    )
}

/// [`build_test_agent`] over the materials, the profile and the frontend a test chooses: the
/// one constructor behind every harness, so a test on another registry builds the same agent.
pub(super) fn build_test_agent_on(
    materials: crate::session::SessionMaterials,
    resolved: ResolvedProfile,
    frontend: Arc<dyn meka_base::frontend::Frontend>,
    registry: crate::tools::ToolRegistry,
) -> Agent {
    let options = AgentOptions {
        streaming: true,
        one_shot: false,
        sandboxed_shell: false,
        gate_tools: None,
        // 80 rather than the shipped default so the tests that switch compaction on keep
        // their round numbers: 160k of a 200k window.
        context_ceiling_percent: 80,
        auto_compact: false,
        compact_checkpoint: false,
        turn_retention: None,
        user_instructions: None,
        user_instructions_count: 0,
        mcp_grace: std::time::Duration::from_secs(0),
        system_prompt_override: Some("test".to_string()),
    };
    Agent::new(
        &crate::session::SessionMaterials {
            skills: meka_base::skills::SkillCache::disabled(),
            memories: crate::store::memory::MemoryStore::disabled(),
            ..materials
        },
        crate::session::SessionCells::new(
            SharedPermission::new(
                meka_base::permission::Permission::Read,
                meka_base::permission::EnabledPermissions::ALL,
            ),
            meka_base::workspace::SharedCwd::new(std::env::temp_dir()),
            meka_base::workspace::SharedRoots::default(),
            PublishedProfile::detached(&resolved),
            frontend,
            &meka_base::paths::Directories::new(None, None),
        ),
        registry,
        options,
        AgentRole::Root,
    )
}

pub(super) fn image_source() -> ImageSource {
    ImageSource::Base64 {
        media_type: "image/png".to_string(),
        data: "QUJD".to_string(),
    }
}

pub(super) const REJECTION: &str = "API returned status 400 Bad Request: the image was specified using \
                             the image/png media type, but the image appears to be a image/jpeg \
                             image";

/// A deferred tool with a documented optional parameter, standing in for mekabridge's
/// `send_file`.
pub(super) struct SendFileFixture;

#[async_trait::async_trait]
impl crate::tools::Tool for SendFileFixture {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "mcp__bridge__send_file".to_string(),
            description: "Send a file to a conversation.".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "Path to the file"},
                    "as_photo": {
                        "type": "boolean",
                        "default": false,
                        "description": "Send as a viewable photo rather than a document.",
                    },
                },
                "required": ["path"]
            }),
            ..Default::default()
        }
    }

    fn required_permission(&self) -> meka_base::permission::Permission {
        meka_base::permission::Permission::Read
    }

    async fn execute(
        &self,
        input: serde_json::Value,
        _context: crate::tools::ToolContext,
    ) -> Result<crate::tools::ToolOutput> {
        // One path that fails, so a test can tell a call that ran and failed from one that
        // never ran: the two are treated differently by the schema advisory's bookkeeping.
        if input.get("path").and_then(serde_json::Value::as_str) == Some("/missing.png") {
            return Ok(crate::tools::ToolOutput::text(
                "No such file: /missing.png".to_string(),
                true,
            ));
        }
        Ok(crate::tools::ToolOutput::text(
            "Sent (message id 1)".to_string(),
            false,
        ))
    }
}

pub(super) fn send_file_registry() -> crate::tools::ToolRegistry {
    let registry = crate::tools::ToolRegistry::new();
    registry.register_load_tool_for_test();
    registry
        .register(Arc::new(SendFileFixture))
        .expect("register fixture");
    registry.mark_deferred("mcp__bridge__send_file");
    registry
}

/// `count` user turns with an answer each, long enough that a cap on the message count would
/// cut it, so a test built on it can fail if one comes back.
pub(super) fn alternating_turns(count: usize) -> Conversation {
    let mut messages = Conversation::new();
    for index in 0..count {
        messages.append(Message::user(format!("question {index}")));
        messages.append(Message::assistant_text(format!("answer {index}")));
    }
    messages
}

pub(super) fn user_message(text: &str) -> Message {
    Message::user(text)
}

pub(super) fn assistant_message(text: &str) -> Message {
    Message {
        role: Role::Assistant,
        content: vec![ContentBlock::Text {
            text: text.to_string(),
            provider_fields: None,
        }],
        provider_fields: None,
    }
}

pub(super) fn assistant_tool_use() -> Message {
    Message {
        role: Role::Assistant,
        content: vec![ContentBlock::ToolUse {
            id: "call_1".to_string(),
            name: "file_read".to_string(),
            input: serde_json::json!({"path": "/tmp/test"}),
            unparsed: None,
            provider_fields: None,
        }],
        provider_fields: None,
    }
}

pub(super) fn tool_result_message() -> Message {
    Message {
        role: Role::User,
        content: vec![ContentBlock::ToolResult {
            tool_use_id: "call_1".to_string(),
            content: vec![ToolResultContent::Text {
                text: "file contents".to_string(),
            }],
            is_error: false,
            display: None,
        }],
        provider_fields: None,
    }
}
