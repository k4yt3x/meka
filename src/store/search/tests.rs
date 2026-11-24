use meka_base::conversation::{Event, Message};

use super::*;

async fn session_saying(store: &Store, lines: &[&str]) -> Uuid {
    let id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create");
    for line in lines {
        store
            .save_event(id, &Event::Append(Message::user(*line)), None)
            .await
            .expect("save");
    }
    id
}

/// A tree reaches the root and its direct children: not a grandchild, and not another root,
/// however well they match and whatever their title says.
#[tokio::test]
async fn a_tree_search_reaches_the_root_and_its_children_only() {
    let store = Store::for_test().await;
    let root = session_saying(&store, &["the root speaks of herons"]).await;
    let spawn = |parent: Uuid, line: &'static str| {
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
            store
                .save_event(id, &Event::Append(Message::user(line)), None)
                .await
                .expect("save");
            id
        }
    };
    let child = spawn(root, "the child speaks of herons").await;
    let grandchild = spawn(child, "the grandchild speaks of herons").await;
    let stranger = session_saying(&store, &["a stranger speaks of herons"]).await;
    store
        .update_session(stranger, super::super::SessionPatch {
            title: Some(Some("herons".to_string())),
            ..Default::default()
        })
        .await
        .expect("title");

    let mut found: Vec<Uuid> = store
        .search_sessions("herons", 10, SessionReach::Tree(root))
        .await
        .expect("search")
        .iter()
        .map(|found| found.session.id)
        .collect();
    found.sort();
    let mut expected = vec![root, child];
    expected.sort();
    assert_eq!(
        found, expected,
        "grandchild {grandchild} and stranger {stranger} are out"
    );
}

/// What Meka wrote to send the model back to work is nobody's words: a search for a word the
/// nudge quoted from the list must not find the session by the nudge.
#[tokio::test]
async fn a_nudges_words_are_not_a_persons() {
    let store = Store::for_test().await;
    let nudged = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create");
    store
        .save_event(
            nudged,
            &Event::Append(Message::nudge_message(
                meka_base::conversation::NudgeKind::Checklist,
                "[Checklist: items are still open, so this turn is not over.]\n\nOpen:\n- 1 \
                     (pending): feed the giraffes\n",
            )),
            None,
        )
        .await
        .expect("save");
    assert!(ids_found(&store, "giraffes").await.is_empty());
    let spoken = session_saying(&store, &["we should feed the giraffes"]).await;
    assert_eq!(ids_found(&store, "giraffes").await, vec![spoken]);
}

async fn ids_found(store: &Store, query: &str) -> Vec<Uuid> {
    store
        .search_sessions(
            query,
            10,
            SessionReach::Store(crate::store::SessionFilter {
                include_children: false,
                ..Default::default()
            }),
        )
        .await
        .expect("search")
        .into_iter()
        .map(|found| found.session.id)
        .collect()
}

/// `-n 0` is every match, as it is on every other listing that takes a count.
#[tokio::test]
async fn a_zero_limit_finds_every_match() {
    let store = Store::for_test().await;
    for _ in 0..3 {
        session_saying(&store, &["egrets by the water"]).await;
    }
    let found = store
        .search_sessions(
            "egrets",
            0,
            SessionReach::Store(crate::store::SessionFilter {
                include_children: false,
                ..Default::default()
            }),
        )
        .await
        .expect("search");
    assert_eq!(found.len(), 3);
    let found = store
        .search_sessions(
            "egrets",
            2,
            SessionReach::Store(crate::store::SessionFilter {
                include_children: false,
                ..Default::default()
            }),
        )
        .await
        .expect("search");
    assert_eq!(found.len(), 2);
}

/// What Meka wrote into a user message is not what the person said: a harness note and the
/// header above an inbox item are not indexed, while the item's own words are.
#[tokio::test]
async fn what_meka_wrote_beside_the_users_words_is_not_indexed() {
    let store = Store::for_test().await;
    let noted = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create");
    store
        .save_event(
            noted,
            &Event::Append(Message {
                role: Role::User,
                content: vec![ContentBlock::HarnessNote {
                    note: "the model produced no visible output".to_string(),
                }],
                provider_fields: None,
            }),
            None,
        )
        .await
        .expect("save");
    let headed = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create");
    store
        .save_event(
            headed,
            &Event::Append(Message {
                role: Role::User,
                content: vec![ContentBlock::Inbox {
                    item_id: None,
                    class: Some(meka_base::conversation::InboxClass::Steer),
                    source: Some("a client".to_string()),
                    body: "the words about egrets".to_string(),
                    text: "[Message from a client, arrived 2026-09-24 12:00 +00:00]\nthe \
                               words about egrets"
                        .to_string(),
                }],
                provider_fields: None,
            }),
            None,
        )
        .await
        .expect("save");

    assert!(
        ids_found(&store, "visible output").await.is_empty(),
        "{noted}"
    );
    assert_eq!(ids_found(&store, "egrets").await, vec![headed]);
    assert!(ids_found(&store, "arrived").await.is_empty());
}

/// The words people exchanged are what a session is found by; a tool's output is not.
#[tokio::test]
async fn a_session_is_found_by_its_words_and_not_by_a_tool_result() {
    use meka_base::conversation::{ContentBlock, Role, ToolResultContent};

    let store = Store::for_test().await;
    let spoken = session_saying(&store, &["let us talk about giraffes today"]).await;
    let tooled = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create");
    store
        .save_event(
            tooled,
            &Event::Append(Message {
                role: Role::User,
                content: vec![ContentBlock::ToolResult {
                    tool_use_id: "t1".to_string(),
                    content: vec![ToolResultContent::Text {
                        text: "giraffes everywhere in this file".to_string(),
                    }],
                    is_error: false,
                    display: None,
                }],
                provider_fields: None,
            }),
            None,
        )
        .await
        .expect("save");

    assert_eq!(ids_found(&store, "giraffes").await, vec![spoken]);
    let found = store
        .search_sessions(
            "giraffes",
            10,
            SessionReach::Store(crate::store::SessionFilter {
                include_children: false,
                ..Default::default()
            }),
        )
        .await
        .expect("search");
    assert_eq!(
        found[0].excerpt.as_deref(),
        Some("let us talk about giraffes today")
    );
}

/// Every term first, any term when that finds nothing, a prefix when that finds nothing
/// either: the memory search's ladder, so a truncated word still finds its session.
#[tokio::test]
async fn the_tiers_widen_only_when_the_narrower_one_finds_nothing() {
    let store = Store::for_test().await;
    let both = session_saying(&store, &["the zebra and the okapi"]).await;
    let one = session_saying(&store, &["only the zebra here"]).await;

    assert_eq!(ids_found(&store, "zebra okapi").await, vec![both]);
    assert_eq!(
        ids_found(&store, "zebra okap").await,
        vec![both],
        "a truncated second word is answered with the narrow set, not with every zebra"
    );
    let any = ids_found(&store, "zebra wombat").await;
    assert!(any.contains(&both) && any.contains(&one), "{any:?}");
    assert_eq!(ids_found(&store, "okap").await, vec![both]);
    assert!(ids_found(&store, "wombat").await.is_empty());
}

/// A title someone set outranks a body match, and a sub-agent's session is hidden as the
/// listing hides it.
#[tokio::test]
async fn a_titled_session_comes_first_and_a_sub_agent_session_stays_hidden() {
    let store = Store::for_test().await;
    let body = session_saying(&store, &["notes on the kestrel migration"]).await;
    let titled = session_saying(&store, &["unrelated words"]).await;
    store
        .update_session(titled, crate::store::SessionPatch {
            title: Some(Some("Kestrel research".to_string())),
            ..Default::default()
        })
        .await
        .expect("title");
    let spawned = session_saying(&store, &["a kestrel seen by a sub-agent"]).await;
    store.mark_spawned_for_test(spawned, body).await;

    let found = store
        .search_sessions(
            "kestrel",
            10,
            SessionReach::Store(crate::store::SessionFilter {
                include_children: false,
                ..Default::default()
            }),
        )
        .await
        .expect("search");
    let ids: Vec<Uuid> = found.iter().map(|found| found.session.id).collect();
    assert_eq!(ids, vec![titled, body]);
    assert_eq!(found[0].excerpt, None, "found by its title alone");
    assert!(
        ids_found(&store, "kestrel").await.len() == 2
            && store
                .search_sessions(
                    "kestrel",
                    10,
                    SessionReach::Store(crate::store::SessionFilter {
                        include_children: true,
                        ..Default::default()
                    })
                )
                .await
                .expect("search")
                .len()
                == 3
    );
}

/// The index follows the table through every door: an appended message is found, a deleted
/// session is not, and an index emptied behind Meka's back is refilled on the next open.
#[tokio::test]
async fn the_index_follows_the_table_and_is_refilled_on_open() {
    let store = Store::for_test().await;
    let session = session_saying(&store, &["a sentence about pelicans"]).await;
    assert_eq!(ids_found(&store, "pelicans").await, vec![session]);

    store
        .run_sql_for_test("DELETE FROM messages_fts WHERE rowid IN (SELECT id FROM messages)")
        .await;
    assert!(ids_found(&store, "pelicans").await.is_empty());
    store.reconcile_search_index_for_test().await;
    assert_eq!(ids_found(&store, "pelicans").await, vec![session]);

    store.delete_session(session).await.expect("delete");
    assert!(ids_found(&store, "pelicans").await.is_empty());
    let (stored, indexed) = store.search_index_counts_for_test().await;
    assert_eq!((stored, indexed), (0, 0), "the cascade reached the index");
}

/// A word of a script written without spaces is found inside a sentence, in its own order,
/// beside a Latin word, and the excerpt shows the sentence as it was written.
#[tokio::test]
async fn a_cjk_word_is_found_inside_a_sentence_and_its_order_matters() {
    let store = Store::for_test().await;
    let sentence = session_saying(&store, &[
        "办公室在深圳南山区的科技园，compaction 也在那里。",
    ])
    .await;
    let reversed = session_saying(&store, &["圳深 is not the same word"]).await;
    let _other = session_saying(&store, &["nothing of the kind here"]).await;

    assert_eq!(ids_found(&store, "深圳").await, vec![sentence]);
    assert_eq!(ids_found(&store, "圳深").await, vec![reversed]);
    assert_eq!(ids_found(&store, "科技").await, vec![sentence]);
    assert_eq!(ids_found(&store, "compaction 深圳").await, vec![sentence]);
    assert_eq!(ids_found(&store, "compaction 深圳 wombat").await, vec![
        sentence
    ]);
    let found = store
        .search_sessions(
            "深圳",
            10,
            SessionReach::Store(crate::store::SessionFilter {
                include_children: false,
                ..Default::default()
            }),
        )
        .await
        .expect("search");
    assert_eq!(
        found[0].excerpt.as_deref(),
        Some("办公室在深圳南山区的科技园，compaction 也在那里。"),
        "the excerpt is the sentence as written, not as indexed"
    );
}

/// The segmenter spaces only where the tokenizer needs it: between two characters of which
/// one is from an unspaced script and neither is a separator already.
#[test]
fn only_unspaced_scripts_are_spaced_and_only_between_word_characters() {
    assert_eq!(space_unspaced_scripts("iphone手机，ok"), "iphone 手 机，ok");
    assert_eq!(
        space_unspaced_scripts("plain latin text."),
        "plain latin text."
    );
    assert_eq!(space_unspaced_scripts("深 圳"), "深 圳");
    assert_eq!(
        space_unspaced_scripts("日本語のテキスト"),
        "日 本 語 の テ キ ス ト"
    );
    assert_eq!(space_unspaced_scripts("한국어 텍스트"), "한 국 어 텍 스 트");
    assert_eq!(space_unspaced_scripts("ภาษาไทย"), "ภ า ษ า ไ ท ย");
    assert_eq!(render_term("深圳", false), "\"深 圳\"");
    assert_eq!(render_term("iphone手机", true), "\"iphone 手 机\"*");
    assert_eq!(render_term("word", false), "\"word\"");
    assert_eq!(
        tiered_expressions(&["a".to_string(), "b".to_string()]),
        vec![
            "\"a\" AND \"b\"",
            "\"a\"* AND \"b\"*",
            "\"a\" OR \"b\"",
            "\"a\"* OR \"b\"*"
        ]
    );
    assert_eq!(tiered_expressions(&["a".to_string()]), vec![
        "\"a\"", "\"a\"*"
    ]);
}

/// An index a build with another definition of the words left behind is built again to this
/// one on the next open, and the definition is what the trigger's text says, so a bumped
/// number is enough to make every store rebuild.
#[tokio::test]
async fn an_index_built_to_another_definition_is_built_again_on_open() {
    let store = Store::for_test().await;
    let session = session_saying(&store, &["办公室在深圳南山区的科技园"]).await;
    assert_eq!(ids_found(&store, "深圳").await, vec![session]);

    // What an earlier build leaves: its own trigger text, and the words indexed unsegmented.
    store
        .run_sql_for_test(
            "DROP TRIGGER messages_after_delete;
                 CREATE TRIGGER messages_after_delete AFTER DELETE ON messages BEGIN
                     DELETE FROM messages_fts WHERE rowid = old.id;
                 END;
                 INSERT INTO messages_fts(messages_fts) VALUES('delete-all');
                 INSERT INTO messages_fts(rowid, text)
                     SELECT id, '办公室在深圳南山区的科技园' FROM messages;",
        )
        .await;
    assert!(ids_found(&store, "深圳").await.is_empty());
    let (stored, indexed) = store.search_index_counts_for_test().await;
    assert_eq!(stored, indexed, "the counts alone cannot tell");

    store.reconcile_search_index_for_test().await;
    assert_eq!(ids_found(&store, "深圳").await, vec![session]);
    store.reconcile_search_index_for_test().await;
    assert_eq!(
        ids_found(&store, "深圳").await,
        vec![session],
        "and a second open finds the trigger current and leaves the index alone"
    );
}

/// A row rewritten in place, from any door, loses its entry through the update trigger and
/// is indexed again to its new words on the next open; the counts alone would not have told.
#[tokio::test]
async fn a_rewritten_row_is_indexed_again_on_the_next_open() {
    let store = Store::for_test().await;
    let session = session_saying(&store, &["the old words about cranes"]).await;
    store
        .run_sql_for_test(
            "UPDATE messages SET content = '[{\"type\":\"text\",\"text\":\"brand new words about herons\"}]'",
        )
        .await;
    assert!(ids_found(&store, "cranes").await.is_empty());
    assert!(ids_found(&store, "herons").await.is_empty());
    store.reconcile_search_index_for_test().await;
    assert_eq!(ids_found(&store, "herons").await, vec![session]);
    assert!(ids_found(&store, "cranes").await.is_empty());
}

/// A fill larger than one batch completes, and leaves one entry per row.
#[tokio::test]
async fn a_fill_larger_than_one_batch_completes() {
    let store = Store::for_test().await;
    let session = session_saying(&store, &["the first row"]).await;
    // Straight into the table, past the insert door, so the rows have no entries: what a
    // door this module does not know about would leave.
    store
        .run_sql_for_test(&format!(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < {})
                 INSERT INTO messages (session_id, kind, content, created_at)
                 SELECT '{session}', 'user_blocks', \
                        json_array(json_object('type', 'text', 'text', 'a pelican numbered ' || i)), \
                        'now' FROM n",
            FILL_BATCH_ROWS + 50
        ))
        .await;
    store.reconcile_search_index_for_test().await;
    let (stored, indexed) = store.search_index_counts_for_test().await;
    assert_eq!(stored, indexed);
    assert_eq!(stored, FILL_BATCH_ROWS as i64 + 51);
    assert_eq!(ids_found(&store, "pelican").await, vec![session]);
}

/// A reply with nothing in it, or with reasoning alone, says no words, so the index holds an
/// empty document for it.
#[test]
fn an_empty_reply_indexes_nothing() {
    assert_eq!(indexed_words("assistant", "[]", None), "");
    let thinking = serde_json::json!([{"type": "thinking",
        "parts": [{"kind": "reasoning", "text": "private"}]}]);
    assert_eq!(indexed_words("assistant", &thinking.to_string(), None), "");
}

/// The definition number and the words a fixture of rows yields are pinned as a pair: a
/// change to what a row contributes without a bump, or a bump without a change, fails here
/// and names what to do.
#[test]
fn the_definition_number_moves_with_the_words() {
    use meka_base::conversation::{ContentBlock, Message};

    fn digest(input: &str) -> u64 {
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        for byte in input.as_bytes() {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        hash
    }
    let blocks = |blocks: Vec<ContentBlock>| serde_json::to_string(&blocks).expect("json");
    let text = |text: &str| ContentBlock::Text {
        text: text.to_string(),
        provider_fields: None,
    };
    let fixture: Vec<(&str, String)> = vec![
        ("user_blocks", blocks(vec![text("plain words here")])),
        (
            "user_blocks",
            blocks(vec![ContentBlock::HarnessNote {
                note: "a note Meka wrote".to_string(),
            }]),
        ),
        (
            "user_blocks",
            blocks(vec![
                ContentBlock::TurnContext {
                    text: "the context block".to_string(),
                },
                ContentBlock::Inbox {
                    item_id: None,
                    class: Some(meka_base::conversation::InboxClass::Followup),
                    source: Some("a client".to_string()),
                    body: "the item".to_string(),
                    text: "[Message from a client, arrived 2026-01-01 00:00 +00:00]\nthe item"
                        .to_string(),
                },
            ]),
        ),
        (
            "assistant",
            blocks(vec![
                ContentBlock::Thinking {
                    parts: vec![meka_base::conversation::ReasoningPart::reasoning("private")],
                    opaque: None,
                    provider_fields: None,
                },
                text("办公室在深圳 iphone手机, a reply"),
                ContentBlock::Refusal {
                    text: "not that part".to_string(),
                    provider_fields: None,
                },
                ContentBlock::ToolUse {
                    id: "t1".to_string(),
                    name: "shell_execute".to_string(),
                    input: serde_json::json!({"command": "ls"}),
                    unparsed: None,
                    provider_fields: None,
                },
            ]),
        ),
        (
            "tool_results",
            blocks(vec![ContentBlock::ToolResult {
                tool_use_id: "t1".to_string(),
                content: vec![meka_base::conversation::ToolResultContent::Text {
                    text: "a listing".to_string(),
                }],
                is_error: false,
                display: None,
            }]),
        ),
        (
            // An invocation contributes the words typed with it, a resource nothing, and the
            // words around it their own.
            "user_blocks",
            blocks(vec![
                ContentBlock::Invocation {
                    kind: meka_base::conversation::InvocationKind::Skill,
                    name: "review".to_string(),
                    directive: "the parser".to_string(),
                    text: "the parser\n\nthe skill's body".to_string(),
                },
                text("compare "),
                ContentBlock::Resource {
                    uri: "file:///a.rs".to_string(),
                    name: "a.rs".to_string(),
                    text: "<resource uri=\"file:///a.rs\">its contents</resource>".to_string(),
                },
                text(" with the old one"),
            ]),
        ),
        (
            // A bare invocation contributes the name it invoked.
            "user_blocks",
            blocks(vec![ContentBlock::Invocation {
                kind: meka_base::conversation::InvocationKind::McpPrompt,
                name: "server:prompt".to_string(),
                directive: String::new(),
                text: "user: the prompt's words".to_string(),
            }]),
        ),
        (
            // A nudge, Meka's words in a block of their own, which contributes nothing.
            "user_blocks",
            blocks(vec![ContentBlock::Nudge {
                kind: meka_base::conversation::NudgeKind::Checklist,
                text: "[Checklist: items are still open, so this turn is not over.]\n\nOpen:\n- 1 \
                           (pending): the item\n"
                    .to_string(),
            }]),
        ),
        (
            COMPACT_BOUNDARY_KIND,
            // Shaped the way compaction writes one: the message the model reads, quotes and
            // sections included, beside the summary as it was written, so the digest covers
            // what a boundary row leaves out as well as what it contributes.
            serde_json::to_string(&Event::CompactBoundary {
                summary: Message {
                    role: Role::User,
                    content: vec![ContentBlock::Summary {
                        text: "[Conversation summary from session compaction]\n\nthe \
                                   summary\n\n> the quoted words\n\n[Post-compaction \
                                   context]\n\nlevel read"
                            .to_string(),
                    }],
                    provider_fields: None,
                },
                replaced_count: 2,
                record: meka_base::conversation::CompactionRecord {
                    written_summary: "the summary".to_string(),
                    ..meka_base::conversation::CompactionRecord::for_test()
                },
                loaded_tools_snapshot: Default::default(),
                checklist_snapshot: Default::default(),
            })
            .expect("json"),
        ),
    ];
    let words = fixture
        .iter()
        .map(|(kind, content)| indexed_words(kind, content, None))
        .collect::<Vec<_>>()
        .join("\u{1e}");
    assert_eq!(
        (INDEXED_WORDS_DEFINITION, digest(&words)),
        (7, 7_437_640_812_775_458_469_u64),
        "the words a row contributes changed, or the definition number moved without them: \
             bump INDEXED_WORDS_DEFINITION and pin the new pair here (the words were: {words:?})"
    );
}

/// An excerpt taken from a compaction summary is marked, since it reads like something a
/// person said and was not.
#[tokio::test]
async fn an_excerpt_from_a_summary_says_so() {
    let store = Store::for_test().await;
    let session = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create");
    store
        .save_event(
            session,
            &Event::CompactBoundary {
                summary: Message {
                    role: Role::User,
                    content: vec![ContentBlock::Summary {
                        text: "[Conversation summary from session compaction]\n\nthe \
                                   summary mentions pelicans"
                            .to_string(),
                    }],
                    provider_fields: None,
                },
                replaced_count: 0,
                record: meka_base::conversation::CompactionRecord {
                    written_summary: "the summary mentions pelicans".to_string(),
                    ..meka_base::conversation::CompactionRecord::for_test()
                },
                loaded_tools_snapshot: Default::default(),
                checklist_snapshot: Default::default(),
            },
            None,
        )
        .await
        .expect("save");
    let found = store
        .search_sessions(
            "pelicans",
            10,
            SessionReach::Store(crate::store::SessionFilter {
                include_children: false,
                ..Default::default()
            }),
        )
        .await
        .expect("search");
    assert_eq!(found[0].session.id, session);
    assert_eq!(
        found[0].excerpt.as_deref(),
        Some("(summary) the summary mentions pelicans")
    );
}

/// A summary contributes the words it was written with, and not what compaction wrote
/// around them: the messages it quotes are rows this index already holds, so a search for a
/// phrase someone wrote would rank the summary beside, or above, the message itself, and the
/// context after the compaction is Meka's.
#[test]
fn a_summary_contributes_the_words_it_was_written_with() {
    let content = serde_json::to_string(&Event::CompactBoundary {
        summary: Message {
            role: Role::User,
            content: vec![ContentBlock::Summary {
                text: "[Conversation summary from session compaction]\n\nbirds were \
                           discussed\n\n> the pelicans nest here\n\n[Post-compaction \
                           context]\n\nlevel read"
                    .to_string(),
            }],
            provider_fields: None,
        },
        replaced_count: 2,
        record: meka_base::conversation::CompactionRecord {
            written_summary: "birds were discussed".to_string(),
            ..meka_base::conversation::CompactionRecord::for_test()
        },
        loaded_tools_snapshot: Default::default(),
        checklist_snapshot: Default::default(),
    })
    .expect("json");
    let words = indexed_words(COMPACT_BOUNDARY_KIND, &content, None);
    assert!(words.contains("birds were discussed"), "{words}");
    assert!(!words.contains("pelicans"), "{words}");
    assert!(!words.contains("level read"), "{words}");
}

/// Every diacritic is folded, so a word typed without them finds the word with them.
#[tokio::test]
async fn a_word_typed_without_its_diacritics_is_found() {
    let store = Store::for_test().await;
    let session = session_saying(&store, &["a trip to Việt Nam and the Häuser there"]).await;
    assert_eq!(ids_found(&store, "viet").await, vec![session]);
    assert_eq!(ids_found(&store, "hauser").await, vec![session]);
}

/// The excerpt is the line the term is in, found through the stem when the index matched an
/// inflection, and cut to its budget.
#[test]
fn an_excerpt_is_the_matching_line_cut_to_fit() {
    let text = "first line\nwe compacted the log yesterday\nthird";
    assert_eq!(
        excerpt_line(text, &["compaction".to_string()]).as_deref(),
        Some("we compacted the log yesterday")
    );
    assert_eq!(
        excerpt_line("nothing here", &["absent".to_string()]).as_deref(),
        Some("nothing here")
    );
    let long = "word ".repeat(100);
    let excerpt = excerpt_line(&long, &["word".to_string()]).expect("a line");
    assert!(excerpt.chars().count() <= EXCERPT_CHARS + 1, "{excerpt}");
    assert!(excerpt.ends_with('…'));
}
