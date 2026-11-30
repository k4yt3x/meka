use meka_base::conversation::Event;

use super::*;

fn boundary(replaced: usize) -> Event {
    Event::CompactBoundary {
        summary: Message::user("[summary]"),
        replaced_count: replaced,
        record: meka_base::conversation::CompactionRecord::for_test(),
        loaded_tools_snapshot: Default::default(),
        checklist_snapshot: Default::default(),
    }
}

/// The history of a session whose first turn a compaction summarized, with one turn after it.
/// `conversation_search` must still see the summarized turn.
fn compacted_history() -> Vec<Message> {
    vec![
        Message::user("the auth token expired unexpectedly"),
        Message::assistant_text("I'll investigate the token refresh path"),
        Message::user("now let's talk about something unrelated"),
    ]
}

#[test]
fn search_finds_pre_compaction_turn_case_insensitively() {
    let messages = compacted_history();
    let out = search_messages(&messages, "AUTH Token", false, 20).expect("search");
    // Message #1 is before the boundary (hidden from the model) but still searchable.
    assert!(out.contains("#1 [user]"), "expected a hit on #1: {out}");
    assert!(out.contains("auth token expired"), "{out}");
}

#[test]
fn search_regex_mode_matches() {
    let messages = compacted_history();
    let out = search_messages(&messages, "tok.n refresh", true, 20).expect("search");
    assert!(out.contains("#2 [assistant]"), "{out}");
}

#[test]
fn search_no_match_reports_zero() {
    let messages = compacted_history();
    let out = search_messages(&messages, "nonexistent phrase", false, 20).expect("search");
    assert!(out.starts_with("No matches"), "{out}");
}

/// The tools read the history every surface shows, so the drop of a call a crash cut, which
/// starts at the summary when the call came straight after one, moves no message: the summary
/// is no message of it, and the call stays where it was said.
#[tokio::test]
async fn a_dropped_call_right_after_a_summary_moves_no_message() {
    use meka_base::conversation::Role;
    let store = Store::for_test().await;
    let session = store
        .create_session(None, "test-profile")
        .await
        .expect("session");
    for message in [
        Message::user("first prompt"),
        Message::assistant_text("first answer"),
    ] {
        store
            .save_event_marking_inbox(session, &Event::Append(message), &[], None)
            .await
            .expect("save");
    }
    store
        .save_compaction(session, &boundary(2), &[], None)
        .await
        .expect("compact");
    let cut = Message {
        role: Role::Assistant,
        content: vec![ContentBlock::ToolUse {
            id: "call-1".to_string(),
            name: "shell_execute".to_string(),
            input: serde_json::json!({"command": "true"}),
            unparsed: None,
            provider_fields: None,
        }],
        provider_fields: None,
    };
    store
        .save_event_marking_inbox(session, &Event::Append(cut), &[], None)
        .await
        .expect("save");
    // A resume drops the call, and the reader's journal writes the drop.
    let repair = store
        .load_conversation(session)
        .await
        .expect("resume")
        .repair
        .expect("the drop");
    store
        .save_event_marking_inbox(session, &repair, &[], None)
        .await
        .expect("save");

    let read = ConversationReadTool {
        store: store.clone(),
        site: site(Permission::Read, session),
    };
    let out = run(&read, serde_json::json!({"start": 1, "limit": 3}))
        .await
        .expect("read");
    assert!(out.starts_with("Messages #1..#3 of 3:"), "{out}");
    assert!(out.contains("#2 [assistant]\nfirst answer"), "{out}");
    assert!(
        out.contains("#3 [assistant]\n[tool call: shell_execute]"),
        "{out}"
    );
}

/// A history as `conversation_read` reads it, with no reply records.
fn unrecorded(messages: Vec<Message>) -> Vec<meka_store::HistoryReply> {
    messages
        .into_iter()
        .map(|message| (message, None))
        .collect()
}

#[test]
fn read_messages_returns_full_turns_by_index() {
    let messages = unrecorded(compacted_history());
    let out = read_messages(&messages, 1, 2, None).expect("read");
    assert!(
        out.contains("#1 [user]") && out.contains("auth token expired"),
        "{out}"
    );
    assert!(
        out.contains("#2 [assistant]") && out.contains("token refresh path"),
        "{out}"
    );
}

/// A reply that did not end as an answer or a round of calls is read with how it stopped, and
/// one cut short with what cut it; any other with nothing added.
#[test]
fn a_reply_is_read_with_how_it_stopped_when_it_did_not_end_as_an_answer() {
    use meka_base::conversation::{ReplyCut, ReplyRecord, Stop, StopReason};
    let record = |stop: Option<StopReason>, cut: Option<ReplyCut>| {
        Some(Box::new(ReplyRecord {
            stop: stop.map(Stop::of),
            cut,
            model: None,
            profile: None,
            usage: None,
            provider_fields: None,
        }))
    };
    let messages = vec![
        (
            Message::assistant_text("half"),
            record(Some(StopReason::MaxTokens), None),
        ),
        (
            Message::assistant_text("so far"),
            record(None, Some(ReplyCut::Interrupted)),
        ),
        (
            Message::assistant_text("done"),
            record(Some(StopReason::EndTurn), None),
        ),
    ];
    let out = read_messages(&messages, 1, 3, None).expect("read");
    assert!(
        out.contains("#1 [assistant]\nhalf\n[stop: max_tokens]"),
        "{out}"
    );
    assert!(
        out.contains("#2 [assistant]\nso far\n[cut: interrupted]"),
        "{out}"
    );
    assert!(out.contains("#3 [assistant]\ndone\n\n"), "{out}");
}

/// A reply's words read apart from its reasoning, and reasoning with no words in it (sealed,
/// with no summary) reads as nothing rather than claiming the words after it.
#[test]
fn a_reply_s_words_read_apart_from_its_reasoning() {
    use meka_base::conversation::{ContentBlock, OpaqueReasoning, ReasoningPart, Role};
    let reply = |thinking: &str| Message {
        role: Role::Assistant,
        content: vec![
            ContentBlock::Thinking {
                parts: vec![ReasoningPart::reasoning(thinking)],
                opaque: Some(OpaqueReasoning::Sealed {
                    encrypted_content: "E".to_string(),
                    id: None,
                    origin: None,
                }),
                provider_fields: None,
            },
            ContentBlock::Text {
                text: "The answer.".to_string(),
                provider_fields: None,
            },
        ],
        provider_fields: None,
    };
    assert_eq!(
        render_message_full(&reply("Worked it out.")),
        "[thinking]\nWorked it out.\n[text]\nThe answer."
    );
    assert_eq!(render_message_full(&reply("")), "The answer.");
}

#[test]
fn read_messages_out_of_range_errors() {
    let messages = unrecorded(compacted_history());
    assert!(read_messages(&messages, 0, 1, None).is_err());
    assert!(read_messages(&messages, 99, 1, None).is_err());
}

/// A parent, its child, the child's child, and an unrelated root, each saying the same word so
/// a search tells reach apart and nothing else.
struct Family {
    store: Store,
    parent: Uuid,
    child: Uuid,
    grandchild: Uuid,
    stranger: Uuid,
}

async fn family() -> Family {
    let store = Store::for_test().await;
    let parent = store
        .create_session(None, "test-profile")
        .await
        .expect("parent");
    let spawn = |parent: Uuid| {
        let store = store.clone();
        async move {
            let (id, _lock) = store
                .create_child_session_for_test(
                    parent,
                    None,
                    Vec::new(),
                    None,
                    "read".to_string(),
                    "test-profile".to_string(),
                )
                .await
                .expect("child");
            id
        }
    };
    let child = spawn(parent).await;
    let grandchild = spawn(child).await;
    let stranger = store
        .create_session(None, "test-profile")
        .await
        .expect("stranger");
    for (id, line) in [
        (parent, "the parent planned the pelicans survey"),
        (child, "the child counted forty pelicans"),
        (grandchild, "the grandchild saw one of the pelicans"),
        (stranger, "a stranger also likes pelicans"),
    ] {
        store
            .save_event_marking_inbox(id, &Event::Append(Message::user(line)), &[], None)
            .await
            .expect("save");
    }
    Family {
        store,
        parent,
        child,
        grandchild,
        stranger,
    }
}

static UUID_LINE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(r"^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\b")
        .expect("a fixed pattern")
});

fn site(permission: Permission, session: Uuid) -> crate::session::ToolSite {
    crate::session::ToolSite::for_test()
        .with_permission(meka_base::permission::SharedPermission::new(
            permission,
            meka_base::permission::EnabledPermissions::ALL,
        ))
        .with_session_id(crate::session::SharedSessionId::new(Some(session)))
}

async fn run(tool: &dyn Tool, input: serde_json::Value) -> Result<String> {
    let output = tool
        .execute(
            input,
            crate::ToolContext::for_test(tokio_util::sync::CancellationToken::new()),
        )
        .await?;
    Ok(output
        .content
        .iter()
        .filter_map(|block| match block {
            meka_base::conversation::ToolResultContent::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n"))
}

#[test]
fn a_search_over_named_logs_groups_by_session_and_names_it_in_the_hint() {
    let first = Uuid::new_v4();
    let second = Uuid::new_v4();
    let logs = vec![
        (first, vec![Message::user("pelicans at dawn")]),
        (second, vec![
            Message::user("nothing here"),
            Message::assistant_text("pelicans at dusk"),
        ]),
    ];
    let out = search_named(&logs, "pelicans", false, 20).expect("search");
    assert!(
        out.contains(&format!(
            "Session {first} (1 message(s)):\n#1 [user] pelicans at dawn"
        )),
        "{out}"
    );
    assert!(
        out.contains(&format!(
            "Session {second} (2 message(s)):\n#2 [assistant] pelicans at dusk"
        )),
        "{out}"
    );
    assert!(
        out.contains(&format!("{{\"session\": \"{first}\", \"start\": 1}}")),
        "the hint names the session: {out}"
    );

    // One cap across every log, so the second log shows nothing once the first used it up.
    let out = search_named(&logs, "pelicans", false, 1).expect("search");
    assert!(
        out.starts_with("2 matches for \"pelicans\" across 2 session(s) (showing first 1):"),
        "{out}"
    );
    assert!(!out.contains(&format!("Session {second}")), "{out}");

    let out = search_named(&logs, "walrus", false, 20).expect("search");
    assert_eq!(
        out,
        "No matches for \"walrus\" in 2 session(s) (3 message(s))."
    );
}

/// Below `unrestricted` a session reads its own log and its direct children's, by full id or
/// by prefix, and nothing else gets one answer whether or not it exists.
#[tokio::test]
async fn a_parent_reads_its_child_s_log_and_nothing_else_below_unrestricted() {
    let family = family().await;
    let read = ConversationReadTool {
        store: family.store.clone(),
        site: site(Permission::Workspace, family.parent),
    };
    let prefix = family.child.to_string()[..8].to_string();
    let out = run(&read, serde_json::json!({"start": 1, "session": prefix}))
        .await
        .expect("a child by prefix");
    assert!(
        out.contains(&format!("in session {}", family.child)) && out.contains("forty pelicans"),
        "{out}"
    );
    let out = run(
        &read,
        serde_json::json!({"start": 1, "session": family.parent.to_string()}),
    )
    .await
    .expect("itself by id");
    assert!(out.contains("pelicans survey"), "{out}");

    let mut refusals = Vec::new();
    for wanted in [family.grandchild, family.stranger, Uuid::new_v4()] {
        let error = run(
            &read,
            serde_json::json!({"start": 1, "session": wanted.to_string()}),
        )
        .await
        .expect_err("refused")
        .to_string();
        refusals.push(error.replace(&wanted.to_string(), "<id>"));
    }
    assert!(
        refusals[0].contains("no readable session '<id>'")
            && refusals[0].contains("`unrestricted`"),
        "{refusals:?}"
    );
    assert!(
        refusals.iter().all(|refusal| refusal == &refusals[0]),
        "one text whether or not the session exists: {refusals:?}"
    );
}

#[tokio::test]
async fn at_unrestricted_every_session_is_readable() {
    let family = family().await;
    let read = ConversationReadTool {
        store: family.store.clone(),
        site: site(Permission::Unrestricted, family.parent),
    };
    for (session, words) in [
        (family.stranger, "stranger also likes"),
        (family.grandchild, "grandchild saw"),
    ] {
        let out = run(
            &read,
            serde_json::json!({"start": 1, "session": session.to_string()}),
        )
        .await
        .expect("readable");
        assert!(out.contains(words), "{out}");
    }
    // A sub-agent at the level reads its parent: the level, not the tree, decides.
    let read = ConversationReadTool {
        store: family.store.clone(),
        site: site(Permission::Unrestricted, family.child),
    };
    let out = run(
        &read,
        serde_json::json!({"start": 1, "session": family.parent.to_string()}),
    )
    .await
    .expect("the parent");
    assert!(out.contains("pelicans survey"), "{out}");
    assert!(
        run(
            &read,
            serde_json::json!({"start": 1, "session": Uuid::new_v4().to_string()}),
        )
        .await
        .is_err(),
        "an unknown id is still unknown"
    );
}

#[tokio::test]
async fn a_search_across_named_sessions_is_grouped_and_bounded() {
    let family = family().await;
    let search = ConversationSearchTool {
        store: family.store.clone(),
        site: site(Permission::Read, family.parent),
    };
    let out = run(
        &search,
        serde_json::json!({
            "query": "pelicans",
            "sessions": [family.child.to_string(), family.parent.to_string()],
        }),
    )
    .await
    .expect("search");
    let child_at = out
        .find(&format!("Session {}", family.child))
        .expect("the child's group");
    let parent_at = out
        .find(&format!("Session {}", family.parent))
        .expect("the parent's group");
    assert!(child_at < parent_at, "groups in the order given: {out}");

    let out = run(
        &search,
        serde_json::json!({"query": "pelicans", "sessions": family.child.to_string()}),
    )
    .await
    .expect("a bare string");
    assert!(out.contains("forty pelicans"), "{out}");

    assert!(
        run(
            &search,
            serde_json::json!({
                "query": "pelicans",
                "sessions": [family.child.to_string(), family.stranger.to_string()],
            }),
        )
        .await
        .is_err(),
        "one id out of reach refuses the whole call"
    );

    let too_many: Vec<String> = (0..=MAX_SEARCHED_SESSIONS)
        .map(|_| family.child.to_string())
        .collect();
    let error = run(
        &search,
        serde_json::json!({"query": "pelicans", "sessions": too_many}),
    )
    .await
    .expect_err("over the cap")
    .to_string();
    assert!(
        error.contains(&format!("at most {MAX_SEARCHED_SESSIONS}")),
        "{error}"
    );

    let out = run(&search, serde_json::json!({"query": "pelicans"}))
        .await
        .expect("own session");
    assert!(
        out.contains("#1 [user] the parent planned") && !out.contains("Session "),
        "omitted means this session, in the single-log shape: {out}"
    );
}

#[tokio::test]
async fn session_list_shows_the_tree_below_unrestricted_and_the_store_s_roots_at_it() {
    let family = family().await;
    let list = SessionListTool {
        store: family.store.clone(),
        site: site(Permission::Workspace, family.parent),
    };
    let out = run(&list, serde_json::json!({})).await.expect("list");
    let rows: Vec<&str> = out.lines().collect();
    assert!(rows[0].starts_with("ID"), "{out}");
    assert!(
        rows[1].starts_with(&family.parent.to_string()),
        "the caller first: {out}"
    );
    let child_row = rows
        .iter()
        .find(|row| row.starts_with(&family.child.to_string()))
        .expect("the child's row");
    assert!(
        child_row.contains(&family.parent.to_string())
            && child_row.contains("the child counted forty pelicans"),
        "{child_row}"
    );
    assert!(
        !out.contains(&family.grandchild.to_string())
            && !out.contains(&family.stranger.to_string()),
        "{out}"
    );
    assert!(
        out.ends_with(&format!("This session: {}", family.parent)),
        "{out}"
    );

    let list = SessionListTool {
        store: family.store.clone(),
        site: site(Permission::Unrestricted, family.parent),
    };
    let out = run(&list, serde_json::json!({})).await.expect("list");
    assert!(
        out.contains(&family.stranger.to_string())
            && out
                .lines()
                .any(|row| row.starts_with(&family.parent.to_string())),
        "{out}"
    );
    assert!(
        !out.lines()
            .any(|row| row.starts_with(&family.child.to_string())),
        "roots only: {out}"
    );
    assert!(
        out.ends_with(&format!("This session: {}", family.parent)),
        "{out}"
    );
}

#[tokio::test]
async fn session_list_says_when_it_cut_the_listing() {
    let family = family().await;
    let list = SessionListTool {
        store: family.store.clone(),
        site: site(Permission::Unrestricted, family.parent),
    };
    let out = run(&list, serde_json::json!({})).await.expect("list");
    assert!(!out.contains("most recent are listed"), "{out}");
    for _ in 0..SESSION_LIST_ROWS {
        family
            .store
            .create_session(None, "test-profile")
            .await
            .expect("one more root");
    }
    let out = run(&list, serde_json::json!({})).await.expect("list");
    assert_eq!(
        out.lines().filter(|line| UUID_LINE.is_match(line)).count(),
        SESSION_LIST_ROWS as usize,
        "{out}"
    );
    assert!(
        out.contains(&format!(
            "Only the {SESSION_LIST_ROWS} most recent are listed"
        )),
        "{out}"
    );
    assert!(
        out.ends_with(&format!("This session: {}", family.parent)),
        "{out}"
    );
}

#[tokio::test]
async fn session_search_finds_within_reach() {
    let family = family().await;
    let search = SessionSearchTool {
        store: family.store.clone(),
        site: site(Permission::Read, family.parent),
    };
    let out = run(&search, serde_json::json!({"query": "pelicans"}))
        .await
        .expect("search");
    assert!(
        out.contains(&family.parent.to_string()) && out.contains(&family.child.to_string()),
        "{out}"
    );
    assert!(
        !out.contains(&family.grandchild.to_string())
            && !out.contains(&family.stranger.to_string()),
        "{out}"
    );

    let search = SessionSearchTool {
        store: family.store.clone(),
        site: site(Permission::Unrestricted, family.parent),
    };
    let out = run(&search, serde_json::json!({"query": "pelicans"}))
        .await
        .expect("search");
    assert!(
        out.contains(&family.stranger.to_string())
            && out.contains(&family.parent.to_string())
            && !out.contains(&family.child.to_string()),
        "roots only without `include_children`: {out}"
    );
    let out = run(
        &search,
        serde_json::json!({"query": "pelicans", "include_children": true}),
    )
    .await
    .expect("search");
    assert!(
        out.contains(&family.child.to_string()) && out.contains(&family.grandchild.to_string()),
        "{out}"
    );
    let out = run(&search, serde_json::json!({"query": "walrus"}))
        .await
        .expect("search");
    assert_eq!(out, "No sessions match \"walrus\".");
}
