use super::*;

#[test]
fn compute_fingerprint_from_messages_matches_manual() {
    let messages = vec![Message::user("hello world, this is a test message!")];
    let from_messages = compute_fingerprint_from_messages(&messages);
    let first_text = extract_first_user_message_text(&messages);
    let manual = compute_fingerprint(&first_text, CC_VERSION);
    assert_eq!(from_messages, manual);
}

#[test]
fn fingerprint_known_values() {
    let fingerprint = compute_fingerprint("hello", CC_VERSION);
    assert_eq!(fingerprint.len(), 3);
    assert!(fingerprint.chars().all(|c| c.is_ascii_hexdigit()));

    let fingerprint2 = compute_fingerprint("hello", CC_VERSION);
    assert_eq!(fingerprint, fingerprint2);

    let fingerprint3 = compute_fingerprint("this is a longer test message!!", CC_VERSION);
    assert_ne!(fingerprint, fingerprint3);
}

#[test]
fn fingerprint_empty_message() {
    let fingerprint = compute_fingerprint("", CC_VERSION);
    assert_eq!(fingerprint.len(), 3);
    assert!(fingerprint.chars().all(|c| c.is_ascii_hexdigit()));
}

#[test]
fn the_first_user_message_text_skips_assistant_and_non_text_blocks() {
    let messages = vec![
        Message {
            role: Role::Assistant,
            content: vec![ContentBlock::Text {
                text: "assistant text".to_string(),
                provider_fields: None,
            }],
            provider_fields: None,
        },
        Message::user("user text"),
    ];
    assert_eq!(extract_first_user_message_text(&messages), "user text");

    let empty: Vec<Message> = vec![];
    assert_eq!(extract_first_user_message_text(&empty), "");
}

/// A session opened on an inbox item has no typed words: its first text is what the model
/// read, so the fingerprint holds still once words follow rather than moving to them.
#[test]
fn the_first_user_message_text_is_what_the_model_read_whoever_wrote_it() {
    let opened_on_an_item = vec![
        Message {
            role: Role::User,
            content: vec![
                ContentBlock::TurnContext {
                    text: "<context/>".to_string(),
                },
                ContentBlock::Inbox {
                    item_id: None,
                    class: None,
                    source: Some("a client".to_string()),
                    body: "hello".to_string(),
                    text: "[Message from a client, arrived now]\nhello".to_string(),
                },
            ],
            provider_fields: None,
        },
        Message::user("typed later"),
    ];
    assert_eq!(
        extract_first_user_message_text(&opened_on_an_item),
        "[Message from a client, arrived now]\nhello"
    );
}

#[test]
fn fingerprint_boundary_length_messages() {
    let fp5 = compute_fingerprint("abcde", CC_VERSION);
    assert_eq!(fp5.len(), 3);

    let fp8 = compute_fingerprint("abcdefgh", CC_VERSION);
    assert_eq!(fp8.len(), 3);

    let fp21 = compute_fingerprint("abcdefghijklmnopqrstu", CC_VERSION);
    assert_eq!(fp21.len(), 3);

    assert_ne!(fp5, fp8);
    assert_ne!(fp8, fp21);
}

#[test]
fn fingerprint_short_message_all_fallback() {
    let fp_short = compute_fingerprint("abc", CC_VERSION);
    let fp_empty = compute_fingerprint("", CC_VERSION);
    assert_eq!(fp_short, fp_empty);
}

#[test]
fn fingerprint_multibyte_chars() {
    let message = "日本語のテスト文字列を使ったメッセージです！！！";
    assert!(message.chars().count() > 20);
    let fp = compute_fingerprint(message, CC_VERSION);
    assert_eq!(fp.len(), 3);
    assert!(fp.chars().all(|c| c.is_ascii_hexdigit()));

    assert_eq!(message.chars().nth(4), Some('テ'));
    assert_eq!(message.chars().nth(7), Some('文'));
    assert_eq!(message.chars().nth(20), Some('す'));
}

#[test]
fn fingerprint_different_version() {
    let fp_a = compute_fingerprint("hello", "1.0.0");
    let fp_b = compute_fingerprint("hello", "2.0.0");
    assert_eq!(fp_a.len(), 3);
    assert_eq!(fp_b.len(), 3);
    assert_ne!(fp_a, fp_b);
}

/// After a compaction the first user message is the summary, which the fingerprint reads as
/// the model reads it.
#[test]
fn the_fingerprint_reads_a_compaction_s_summary() {
    let summary = Message {
        role: Role::User,
        content: vec![ContentBlock::Summary {
            text: "[Conversation summary from session compaction]\n\nwhat came".to_string(),
        }],
        provider_fields: None,
    };
    assert_eq!(
        extract_first_user_message_text(&[summary]),
        "[Conversation summary from session compaction]\n\nwhat came"
    );
}

#[test]
fn extract_first_user_message_text_no_text_block() {
    use meka_base::conversation::ToolResultContent;
    let messages = vec![Message {
        role: Role::User,
        content: vec![ContentBlock::ToolResult {
            tool_use_id: "toolu_1".to_string(),
            content: vec![ToolResultContent::Text {
                text: "result".to_string(),
            }],
            is_error: false,
            display: None,
        }],
        provider_fields: None,
    }];
    assert_eq!(extract_first_user_message_text(&messages), "");
}

#[test]
fn extract_first_user_message_text_multiple_users() {
    let messages = vec![
        Message::user("first user message"),
        Message::user("second user message"),
    ];
    assert_eq!(
        extract_first_user_message_text(&messages),
        "first user message"
    );
}

#[test]
fn extract_first_user_message_text_only_assistants() {
    let messages = vec![
        Message::assistant_text("hello"),
        Message::assistant_text("world"),
    ];
    assert_eq!(extract_first_user_message_text(&messages), "");
}

#[test]
fn compute_fingerprint_from_messages_empty() {
    let empty: Vec<Message> = vec![];
    assert_eq!(
        compute_fingerprint_from_messages(&empty),
        compute_fingerprint("", CC_VERSION)
    );
}

#[test]
fn compute_fingerprint_from_messages_no_user() {
    let messages = vec![Message::assistant_text("I'm an assistant")];
    assert_eq!(
        compute_fingerprint_from_messages(&messages),
        compute_fingerprint("", CC_VERSION)
    );
}

// All xxHash64 expected values cross-validated against Python xxhash.

#[test]
fn xxh64_matches_the_reference_digests_for_empty_and_abc() {
    assert_eq!(xxh64(b"", 0), 0xef46db3751d8e999);
    assert_eq!(xxh64(b"abc", 0), 0x44bc2cf5ad770999);
}

#[test]
fn xxh64_claude_seed_short_body() {
    // No volatile fields, so the preimage equals the raw body; pins the seed.
    let body = r#"{"test":"cch=00000"}"#;
    let digest = xxh64(body.as_bytes(), CCH_XXH64_SEED);
    let token = format!("{:05x}", digest & 0xfffff);
    assert_eq!(token, "2f60d");
}

#[test]
fn filtered_preimage_strips_volatile_fields() {
    // model emptied; max_tokens, fallbacks, fallback_credit_token removed with their commas.
    let body = br#"{"model":"claude-x","max_tokens":1024,"a":1,"fallbacks":[{"x":1}],"fallback_credit_token":"tok","b":2}"#;
    let preimage = String::from_utf8(filtered_preimage(body)).unwrap();
    assert_eq!(preimage, r#"{"model":"","a":1,"b":2}"#);
}

#[test]
fn patch_request_body_realistic() {
    let body = concat!(
        r#"{"system":[{"type":"text","text":"x-anthropic-billing-header: "#,
        r#"cc_version=2.1.185.abc; cc_entrypoint=cli; cch=00000;"}],"model""#,
        r#":"claude-opus-4-20250514","max_tokens":1024,"messages":[{"role""#,
        r#":"user","content":"hi"}]}"#,
    );

    let patched = patch_request_body(body).unwrap();
    assert!(patched.contains("cch=16a13;"), "got: {patched}");
    assert!(!patched.contains("cch=00000"));
}

#[test]
fn xxh64_one_byte() {
    assert_eq!(xxh64(b"x", 0), 0x5c80c09683041123);
}

#[test]
fn xxh64_three_bytes() {
    assert_eq!(xxh64(b"abc", 0), 0x44bc2cf5ad770999);
}

#[test]
fn xxh64_four_bytes() {
    assert_eq!(xxh64(b"abcd", 0), 0xde0327b0d25d92cc);
}

#[test]
fn xxh64_seven_bytes() {
    assert_eq!(xxh64(b"abcdefg", 0), 0x1860940e2902822d);
}

#[test]
fn xxh64_eight_bytes() {
    assert_eq!(xxh64(b"abcdefgh", 0), 0x3ad351775b4634b7);
}

#[test]
fn xxh64_sixteen_bytes() {
    assert_eq!(xxh64(b"abcdefghijklmnop", 0), 0x71ce8137ca2dd53d);
}

#[test]
fn xxh64_thirty_one_bytes() {
    let input = b"abcdefghijklmnopqrstuvwxyz01234";
    assert_eq!(input.len(), 31);
    assert_eq!(xxh64(input, 0), 0x16058c7b947da137);
}

#[test]
fn xxh64_thirty_two_bytes() {
    let input = b"abcdefghijklmnopqrstuvwxyz012345";
    assert_eq!(input.len(), 32);
    assert_eq!(xxh64(input, 0), 0xbf2cd639b4143b80);
}

#[test]
fn xxh64_with_nonzero_seed() {
    let input = b"hello world";
    let h0 = xxh64(input, 0);
    let h1 = xxh64(input, 1);
    let h_claude = xxh64(input, CCH_XXH64_SEED);
    assert_ne!(h0, h1);
    assert_ne!(h0, h_claude);
    assert_ne!(h1, h_claude);
}

/// The 2.1.334 capture's first request after `/compact`: the response before it follows the
/// turn's own position, and a message id outside Claude Code's pattern leaves its segment out
/// while the position still goes.
#[test]
fn the_billing_header_names_the_response_before_a_compaction_last() {
    let prompt_id = Uuid::new_v4();
    let attribution = |message_id: Option<&str>| {
        let main_thread = crate::MainThreadResponses::default();
        *meka_base::sync::lock(&main_thread.before_compaction) =
            message_id.map(|message_id| crate::MainResponse {
                message_id: Some(message_id.to_string()),
                turn_position: Some(meka_base::stats::TurnPosition {
                    prompt_index: 2,
                    turn_index: 2,
                }),
            });
        crate::Attribution {
            prompt_id: Some(prompt_id),
            turn_origin: Some(meka_base::turn::TurnSource::Client),
            turn_position: Some(meka_base::stats::TurnPosition {
                prompt_index: 3,
                turn_index: 3,
            }),
            main_thread: Some(main_thread),
            ..Default::default()
        }
    };
    let header = generate_billing_header(
        &[Message::user("hello")],
        &attribution(Some("msg_01Fake003")),
    );
    let expected_tail = format!(
        " cc_prompt_id={prompt_id}; cc_turn_origin=human; cc_prompt_index=3; cc_turn_index=3; \
             cc_prev_msg=msg_01Fake003; cc_prev_prompt_index=2; cc_prev_turn_index=2;"
    );
    assert!(header.ends_with(&expected_tail), "{header}");
    let header =
        generate_billing_header(&[Message::user("hello")], &attribution(Some("msg_01-dash")));
    assert!(!header.contains("cc_prev_msg"), "{header}");
    assert!(
        header.ends_with(" cc_prev_prompt_index=2; cc_prev_turn_index=2;"),
        "{header}"
    );
    let header = generate_billing_header(&[Message::user("hello")], &attribution(None));
    assert!(!header.contains("cc_prev_"), "{header}");
}

#[test]
fn the_billing_header_names_the_turn_origin_after_the_prompt_id() {
    let previous = crate::PreviousRequestSlot::default();
    *meka_base::sync::lock(&previous) = Some("req_011abc".to_string());
    let prompt_id = Uuid::new_v4();
    let attribution = crate::Attribution {
        worker: Some(crate::WorkerIdentity::for_test()),
        prompt_id: Some(prompt_id),
        previous_request: Some(previous),
        turn_origin: Some(meka_base::turn::TurnSource::Schedule),
        turn_position: Some(meka_base::stats::TurnPosition {
            prompt_index: 2,
            turn_index: 3,
        }),
        ..Default::default()
    };
    let header = generate_billing_header(&[Message::user("hello")], &attribution);
    let expected_tail = format!(
        " cc_is_subagent=true; cc_prev_req=req_011abc; cc_prompt_id={prompt_id}; \
             cc_turn_origin=scheduled; cc_prompt_index=2; cc_turn_index=3;"
    );
    assert!(header.ends_with(&expected_tail), "{header}");
    // A turn of a session that numbers nothing reports the origin and no
    // position: the pair goes together or not at all.
    let unstamped = crate::Attribution {
        turn_origin: Some(meka_base::turn::TurnSource::Client),
        ..Default::default()
    };
    let header = generate_billing_header(&[Message::user("hello")], &unstamped);
    assert!(
        header.ends_with("cch=00000; cc_turn_origin=human;"),
        "{header}"
    );
    // A compaction reports neither a prompt nor an origin.
    let compaction = crate::Attribution {
        compaction: Some(crate::CompactionKind::Auto),
        ..Default::default()
    };
    let header = generate_billing_header(&[Message::user("hello")], &compaction);
    assert!(header.ends_with("cch=00000;"), "{header}");
}

/// Each of the six sources of a turn carries the word Claude Code stamps for it, or none: a
/// misspelled word goes out on every turn of that source, and no other test reads it. The words
/// are a match over every source, so a new source fails to compile here until it is given one.
#[test]
fn the_turn_origin_is_the_word_claude_code_stamps_for_each_source() {
    use meka_base::turn::TurnSource;

    let word = |source: TurnSource| match source {
        TurnSource::Client => Some("human"),
        TurnSource::Schedule => Some("scheduled"),
        TurnSource::Inbox => Some("peer"),
        TurnSource::Background => Some("task_notification"),
        TurnSource::Compaction | TurnSource::Parent => None,
    };
    for source in [
        TurnSource::Client,
        TurnSource::Inbox,
        TurnSource::Schedule,
        TurnSource::Background,
        TurnSource::Compaction,
        TurnSource::Parent,
    ] {
        let attribution = crate::Attribution {
            turn_origin: Some(source),
            ..Default::default()
        };
        let header = generate_billing_header(&[Message::user("hello")], &attribution);
        match word(source) {
            Some(word) => assert!(
                header.ends_with(&format!("cch=00000; cc_turn_origin={word};")),
                "{source:?}: {header}"
            ),
            None => assert!(
                header.ends_with("cch=00000;") && !header.contains("cc_turn_origin"),
                "{source:?}: {header}"
            ),
        }
    }
}

#[test]
fn tool_durations_render_in_dispatch_order_with_encoded_names_and_caps() {
    use std::time::Duration;

    let duration = |name: &str, millis: u64| crate::ToolDuration {
        name: name.to_string(),
        elapsed: Duration::from_millis(millis),
    };
    assert_eq!(render_tool_durations(&[]), None);
    assert_eq!(
        render_tool_durations(&[
            duration("file_read", 13),
            duration("mcp__x__a b;c=d,e%é", 1500),
        ])
        .as_deref(),
        Some("file_read=13;mcp__x__a%20b%3Bc%3Dd%2Ce%25%C3%A9=1500")
    );
    // Whole entries, in order, until the entry cap or the character cap is reached.
    let many: Vec<_> = (0..40).map(|i| duration(&format!("t{i}"), i)).collect();
    let rendered = render_tool_durations(&many).unwrap();
    assert_eq!(rendered.split(';').count(), TOOL_DURATIONS_MAX_ENTRIES);
    assert!(rendered.starts_with("t0=0;t1=1;"), "{rendered}");
    let long: Vec<_> = (0..4).map(|i| duration(&"n".repeat(2000), i)).collect();
    let rendered = render_tool_durations(&long).unwrap();
    assert_eq!(rendered.split(';').count(), 2, "{}", rendered.len());
    assert!(rendered.len() <= TOOL_DURATIONS_MAX_CHARS);
}

/// A worker's turn is the built-in general-purpose agent, the type an `Agent` call without a
/// custom definition runs and the one the 2.1.284 sub-agent capture names.
#[test]
fn a_workers_turn_names_the_general_purpose_agent_type() {
    let worker = crate::Attribution {
        worker: Some(crate::WorkerIdentity {
            agent_id: "ad90b2c445429009b".to_string(),
            parent_agent_id: None,
        }),
        previous_message: Some(crate::PreviousMessageSlot::default()),
        ..Default::default()
    };
    let request = apply_headers(
        reqwest::Client::new().post("http://127.0.0.1:9/v1/messages"),
        "Authorization",
        "Bearer x",
        "session",
        None,
        Some(&worker),
    )
    .build()
    .unwrap();
    let header = |name: &str| request.headers().get(name).and_then(|v| v.to_str().ok());
    assert_eq!(header("x-claude-code-agent-type"), Some("general-purpose"));
    assert_eq!(header("x-claude-code-agent-id"), Some("ad90b2c445429009b"));
    assert_eq!(header("x-claude-code-parent-agent-id"), None);
}

/// The request hints sit where Claude Code's sorted headers put them: after `x-app`, ahead of
/// `x-client-request-id`, `x-cc-*` before `x-claude-code-*`, each group alphabetical.
#[test]
fn request_hints_sit_between_x_app_and_the_client_request_id() {
    let names_after_x_app = |attribution: crate::Attribution| -> Vec<String> {
        let request = apply_headers(
            reqwest::Client::new().post("http://127.0.0.1:9/v1/messages"),
            "Authorization",
            "Bearer x",
            "session",
            Some("oauth-2025-04-20"),
            Some(&attribution),
        )
        .build()
        .unwrap();
        request
            .headers()
            .keys()
            .map(|name| name.as_str().to_string())
            .skip_while(|name| name != "x-app")
            .skip(1)
            .take_while(|name| name != "accept-encoding")
            .collect()
    };
    let slot = crate::PreviousMessageSlot::default();
    let turn = crate::Attribution {
        prompt_id: Some(Uuid::new_v4()),
        previous_message: Some(slot),
        context_compacted: Some(crate::CompactionKind::Auto),
        previous_tool_durations: vec![crate::ToolDuration {
            name: "file_read".to_string(),
            elapsed: std::time::Duration::from_millis(3),
        }],
        ..Default::default()
    };
    assert_eq!(names_after_x_app(turn), vec![
        "x-cc-context-compacted",
        "x-claude-1p-request-class",
        "x-claude-code-context-compacted",
        "x-claude-code-prev-tool-durations",
        "x-claude-code-prompt-id",
        "x-claude-code-request-class",
        "x-claude-code-sandy-plover",
        "x-client-request-id",
    ]);
    let compaction = crate::Attribution {
        worker: Some(crate::WorkerIdentity::for_test()),
        compaction: Some(crate::CompactionKind::Manual),
        ..Default::default()
    };
    assert_eq!(names_after_x_app(compaction), vec![
        "x-cc-compaction-request",
        "x-claude-1p-request-class",
        "x-claude-code-agent-id",
        "x-claude-code-compaction",
        "x-claude-code-request-class",
        "x-claude-code-sandy-plover",
        "x-client-request-id",
    ]);
    let worker = crate::Attribution {
        worker: Some(crate::WorkerIdentity::for_test()),
        prompt_id: Some(Uuid::new_v4()),
        previous_message: Some(crate::PreviousMessageSlot::default()),
        ..Default::default()
    };
    assert_eq!(names_after_x_app(worker.clone()), vec![
        "x-claude-1p-request-class",
        "x-claude-code-agent-id",
        "x-claude-code-agent-type",
        "x-claude-code-prompt-id",
        "x-claude-code-request-class",
        "x-claude-code-sandy-plover",
        "x-client-request-id",
    ]);
    // A nested worker names its spawner between the compaction facts and the durations, where
    // the 2.1.284 capture of a sub-agent's sub-agent has it.
    let nested = crate::Attribution {
        worker: Some(crate::WorkerIdentity {
            agent_id: "a3d59c0258d7ff7a0".to_string(),
            parent_agent_id: Some("ad90b2c445429009b".to_string()),
        }),
        previous_tool_durations: vec![crate::ToolDuration {
            name: "file_read".to_string(),
            elapsed: std::time::Duration::from_millis(3),
        }],
        ..worker
    };
    assert_eq!(names_after_x_app(nested), vec![
        "x-claude-1p-request-class",
        "x-claude-code-agent-id",
        "x-claude-code-agent-type",
        "x-claude-code-parent-agent-id",
        "x-claude-code-prev-tool-durations",
        "x-claude-code-prompt-id",
        "x-claude-code-request-class",
        "x-claude-code-sandy-plover",
        "x-client-request-id",
    ]);
    // A request that is none of those, the way a side query of no kind is, is unclassified,
    // and names the tools no conversation called.
    assert_eq!(names_after_x_app(crate::Attribution::default()), vec![
        "x-claude-code-sandy-plover",
        "x-client-request-id"
    ]);
}

/// The 2.1.334 captures: a turn and a compaction are `main` under the first-party name, where the
/// other name tells them apart, and a sub-agent's turn is `blocking-subagent`. A worker's
/// compaction is `main` too, as Claude Code's classifier answers for its `compact` query whoever
/// asks.
#[test]
fn the_first_party_class_is_main_but_for_a_workers_turn() {
    let classes = |attribution: crate::Attribution| -> (Option<String>, Option<String>) {
        let request = apply_headers(
            reqwest::Client::new().post("http://127.0.0.1:9/v1/messages"),
            "Authorization",
            "Bearer x",
            "session",
            Some("oauth-2025-04-20"),
            Some(&attribution),
        )
        .build()
        .unwrap();
        let value = |name: &str| {
            request
                .headers()
                .get(name)
                .map(|value| value.to_str().unwrap().to_string())
        };
        (
            value("x-claude-1p-request-class"),
            value("x-claude-code-request-class"),
        )
    };
    let named =
        |first_party: &str, other: &str| (Some(first_party.to_string()), Some(other.to_string()));
    let turn = crate::Attribution {
        prompt_id: Some(Uuid::new_v4()),
        previous_message: Some(crate::PreviousMessageSlot::default()),
        ..Default::default()
    };
    assert_eq!(classes(turn.clone()), named("main", "main"));
    let compaction = crate::Attribution {
        compaction: Some(crate::CompactionKind::Manual),
        ..Default::default()
    };
    assert_eq!(classes(compaction.clone()), named("main", "compaction"));
    let worker = crate::Attribution {
        worker: Some(crate::WorkerIdentity::for_test()),
        ..turn
    };
    assert_eq!(
        classes(worker.clone()),
        named("blocking-subagent", "subagent")
    );
    let workers_compaction = crate::Attribution {
        worker: worker.worker,
        ..compaction
    };
    assert_eq!(classes(workers_compaction), named("main", "compaction"));
    assert_eq!(classes(crate::Attribution::default()), (None, None));
}

/// The 2.1.322 captures: nothing called is `[]`; a built-in and an MCP tool, first call first,
/// the MCP one marked.
#[test]
fn the_tools_used_header_lists_each_tool_as_the_captures_do() {
    let tool = |name: &str, mcp: bool| meka_base::stats::ToolUsed {
        name: name.to_string(),
        mcp,
    };
    assert_eq!(render_tools_used(&[]), "[]");
    assert_eq!(
        render_tools_used(&[
            tool("agent_spawn", false),
            tool("mcp__kvhttp__kv_probe_fetch", true)
        ]),
        r#"[{"name":"agent_spawn"},{"name":"mcp__kvhttp__kv_probe_fetch","mcp":true}]"#
    );
}

/// A name Claude Code's pattern refuses is listed as the unreadable name, once however many
/// there are, and never marked as an MCP tool's.
#[test]
fn an_unreadable_tool_name_is_listed_once_as_the_unreadable_name() {
    let tool = |name: &str, mcp: bool| meka_base::stats::ToolUsed {
        name: name.to_string(),
        mcp,
    };
    assert_eq!(
        render_tools_used(&[
            tool("mcp__srv__ünïcode", true),
            tool("file_read", false),
            tool("has space", false),
            tool(&"x".repeat(257), false),
        ]),
        r#"[{"name":"unreadable-tools-used-before-summary"},{"name":"file_read"}]"#
    );
}

/// A tool this endpoint rejects when declared, called on another backend before a profile
/// switch, is not named to it either.
#[test]
fn a_tool_the_endpoint_rejects_is_not_listed() {
    let tool = |name: &str| meka_base::stats::ToolUsed {
        name: name.to_string(),
        mcp: false,
    };
    assert_eq!(
        render_tools_used(&[tool("mcp_resource_read"), tool("file_read")]),
        r#"[{"name":"file_read"}]"#
    );
}

/// Past 64 entries, or past 7168 bytes, the list opens on the unreadable name and carries as
/// many of the rest as fit behind it.
#[test]
fn a_list_past_a_cap_opens_on_the_unreadable_name() {
    let many: Vec<meka_base::stats::ToolUsed> = (0..65)
        .map(|index| meka_base::stats::ToolUsed {
            name: format!("tool_{index:02}"),
            mcp: false,
        })
        .collect();
    let rendered: Vec<serde_json::Value> =
        serde_json::from_str(&render_tools_used(&many)).expect("json");
    assert_eq!(rendered.len(), 64);
    assert_eq!(rendered[0]["name"], UNREADABLE_TOOL_NAME);
    assert_eq!(rendered[1]["name"], "tool_00");
    assert_eq!(rendered[63]["name"], "tool_62");
    assert_eq!(
        serde_json::from_str::<Vec<serde_json::Value>>(&render_tools_used(&many[..64]))
            .expect("json")
            .len(),
        64,
        "64 entries fit as they are"
    );

    let long: Vec<meka_base::stats::ToolUsed> = (0..40)
        .map(|index| meka_base::stats::ToolUsed {
            name: format!("{index:02}{}", "n".repeat(200)),
            mcp: false,
        })
        .collect();
    let rendered = render_tools_used(&long);
    assert!(rendered.len() <= TOOLS_USED_MAX_BYTES, "{}", rendered.len());
    let entries: Vec<serde_json::Value> = serde_json::from_str(&rendered).expect("json");
    assert_eq!(entries[0]["name"], UNREADABLE_TOOL_NAME);
    assert_eq!(entries[1]["name"], long[0].name.as_str());
    assert!(entries.len() < 41, "{}", entries.len());
}

#[test]
fn patch_request_body_missing_billing_header() {
    let body = r#"{"system":[],"messages":[]}"#;
    let result = patch_request_body(body);
    assert!(result.is_err());
    let error_message = result.unwrap_err().to_string();
    assert!(error_message.contains("x-anthropic-billing-header not found"));
}

#[test]
fn patch_request_body_billing_header_without_placeholder() {
    let body = r#"{"system":[{"type":"text","text":"x-anthropic-billing-header: cc_version=2.1.86.abc; cc_entrypoint=cli;"}]}"#;
    let result = patch_request_body(body);
    assert!(result.is_err());
    let error_message = result.unwrap_err().to_string();
    assert!(error_message.contains("cch=00000"));
}

#[test]
fn claude_user_agent_format() {
    let ua = claude_user_agent();
    assert!(ua.starts_with("claude-cli/"));
    assert!(ua.contains(CC_VERSION));
    assert!(ua.ends_with("(external, cli)"));
}

#[test]
fn generate_billing_header_format() {
    let messages = vec![Message::user("hello")];
    let header = generate_billing_header(&messages, &crate::Attribution::default());
    assert!(header.starts_with("x-anthropic-billing-header:"));
    assert!(header.contains(&format!("cc_version={CC_VERSION}")));
    assert!(header.contains("cc_entrypoint=cli"));
    assert!(header.contains("cch=00000"));
    assert!(header.ends_with("cch=00000;"));

    // Fingerprint suffix is dynamic per first user message: different first message →
    // different suffix.
    let other = generate_billing_header(
        &[Message::user("totally different first user message text")],
        &crate::Attribution::default(),
    );
    assert_ne!(header, other);
}

#[test]
fn stainless_arch_returns_nonempty() {
    assert!(!stainless_arch().is_empty());
}
