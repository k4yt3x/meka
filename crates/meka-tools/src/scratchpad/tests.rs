use meka_base::conversation::{ContentBlock, Role};
use tokio_util::sync::CancellationToken;

use super::*;

/// A spilled output keeps its entry, its size and its opening as fields, and reads as the
/// reference the model follows, with `...` only where the opening stops short of the whole.
#[test]
fn a_large_output_keeps_its_opening_and_reads_as_a_reference() {
    let output = format!("{}\nlast line\n", "x".repeat(PREVIEW_BYTES));
    let spilled = large_output("shell_execute_abc_1".to_string(), &output);
    let ToolResultContent::LargeOutput {
        scratchpad_entry,
        size_bytes,
        preview,
    } = &spilled
    else {
        panic!("a large output, got {spilled:?}");
    };
    assert_eq!(scratchpad_entry, "shell_execute_abc_1");
    assert_eq!(*size_bytes, output.len());
    assert_eq!(preview, &output[..PREVIEW_BYTES]);
    let rendered = ContentBlock::tool_result_text_content(std::slice::from_ref(&spilled));
    assert!(
        rendered.starts_with("<large-output name=\"shell_execute_abc_1\"")
            && rendered.ends_with("\n...\n</large-output>"),
        "{rendered}"
    );
    let whole = large_output("entry".to_string(), "whole");
    let rendered = ContentBlock::tool_result_text_content(std::slice::from_ref(&whole));
    assert!(rendered.ends_with("whole\n</large-output>"), "{rendered}");
}

fn session_id_for_test(uuid: Uuid) -> crate::session::SharedSessionId {
    crate::session::SharedSessionId::new(Some(uuid))
}

fn make_assistant_message(tool_calls: Vec<(&str, &str, serde_json::Value)>) -> Message {
    Message {
        role: Role::Assistant,
        content: tool_calls
            .into_iter()
            .map(|(id, name, input)| ContentBlock::ToolUse {
                id: id.to_string(),
                name: name.to_string(),
                input,
                unparsed: None,
                provider_fields: None,
            })
            .collect(),
        provider_fields: None,
    }
}

// -- persist_oversized_results --

/// `scratchpad_save_file` is fenced by the scope it was built with, and stamps the tracker.
///
/// Every other test here builds the tool with `WriteScope::unconfined()`, so replacing
/// `&self.scope` with a fresh unconfined scope would leave them green, and this tool is
/// described to the model as the scratchpad's `file_write`, so that would be a full write door
/// outside the boundary at `workspace`. A save that is not recorded makes the next
/// `file_write`/`file_edit` on the same path refuse Meka's own bytes as someone else's.
#[tokio::test]
async fn saving_a_file_is_fenced_by_its_scope_and_records_the_write() {
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = meka_base::workspace::canonical_for_test(temp.path()).join("work");
    std::fs::create_dir_all(&workspace).expect("workspace");
    let outside = meka_base::workspace::canonical_for_test(temp.path()).join("outside");
    std::fs::create_dir_all(&outside).expect("outside");

    let manager = Store::for_test().await;
    let session_id = manager
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create");
    manager
        .save_scratchpad_entry(session_id, "report", "FINDINGS")
        .await
        .expect("seed");

    let read_tracker: crate::ReadTracker =
        std::sync::Arc::new(tokio::sync::RwLock::new(std::collections::HashMap::new()));
    let tool = ScratchpadSaveFileTool {
        read_tracker: std::sync::Arc::clone(&read_tracker),
        scope: meka_base::workspace::WriteScope::confined(vec![workspace.clone()]),
        store: manager,
        parent_session_id: None,
        inherited_names: Vec::new(),
        site: crate::session::ToolSite::for_test()
            .with_cwd(meka_base::workspace::SharedCwd::new(workspace.clone()))
            .with_session_id(session_id_for_test(session_id)),
    };

    // Outside the one root: refused, and nothing lands.
    let escaped = outside.join("leaked.txt");
    let refused = tool
        .execute(
            serde_json::json!({
                "name": "report",
                "path": escaped.to_str().expect("path"),
                "force": true,
            }),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await;
    let refused_text = match refused {
        Err(error) => error.to_string(),
        Ok(output) => {
            meka_base::conversation::ContentBlock::tool_result_text_content(&output.content)
        }
    };
    assert!(
        !escaped.exists(),
        "a save outside the workspace must not land: {refused_text}"
    );

    // Inside it: lands, and the tracker records that Meka was the writer.
    let inside = workspace.join("report.txt");
    tool.execute(
        serde_json::json!({
            "name": "report",
            "path": inside.to_str().expect("path"),
            "force": true,
        }),
        crate::ToolContext::for_test(CancellationToken::new()),
    )
    .await
    .expect("a save inside the workspace must succeed");
    assert_eq!(
        std::fs::read_to_string(&inside).expect("read back"),
        "FINDINGS"
    );
    assert!(
        read_tracker.read().await.contains_key(&inside),
        "the write must be stamped, or the next file_write blames someone else for it"
    );
}

#[tokio::test]
async fn persist_oversized_results_replaces_large_text() {
    let manager = Store::for_test().await;
    let session_id = manager
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create");

    let large_text = "x".repeat(MAX_INLINE_RESULT_BYTES + 1000);
    let assistant_msg =
        make_assistant_message(vec![("call-1", "shell_execute", serde_json::json!({}))]);
    let mut results = vec![ContentBlock::ToolResult {
        tool_use_id: "call-1".to_string(),
        content: vec![ToolResultContent::Text {
            text: large_text.clone(),
        }],
        is_error: false,
        display: None,
    }];

    persist_oversized_results(
        &manager,
        session_id,
        &assistant_msg,
        &mut results,
        &std::collections::HashMap::new(),
    )
    .await
    .expect("persist");

    if let ContentBlock::ToolResult { content, .. } = &results[0] {
        let text = ContentBlock::tool_result_text_content(content);
        assert!(text.contains("<large-output"));
        // The tool name still leads, so the handle stays recognizable; the call-id tail after
        // it is what makes it unique (see the collision test below).
        assert!(text.contains("name=\"shell_execute_"), "{}", text);
        assert!(text.contains("scratchpad_read"));
        assert!(!text.contains(&large_text));
    } else {
        panic!("expected ToolResult");
    }

    let name = format!("shell_execute_{}_1", short_call_id("call-1"));
    let loaded = manager
        .load_scratchpad_entry(session_id, &name)
        .await
        .expect("load");
    assert_eq!(loaded, Some(large_text));
}

/// The column is cut by characters: an imported archive's stamp may put a multi-byte
/// character where Meka's own stamps never have one, and a byte slice there would panic the
/// listing and the turn with it.
#[test]
fn the_created_column_is_cut_by_characters() {
    assert_eq!(
        created_at_column("2026-09-29T10:00:00+00:00"),
        "2026-09-29T10:00:00"
    );
    let cut = created_at_column("2026-09-29T10:00:0é and more");
    assert_eq!(cut.chars().count(), 19);
    assert!(cut.ends_with('é'));
}

/// A spill takes a name the store does not hold: the provider owns the call id, and one that
/// numbers calls from zero every turn, or sends none, gives a later turn's spill the name of an
/// earlier one, which `INSERT OR REPLACE` then silently replaces under the handle the model
/// still holds.
#[tokio::test]
async fn a_spill_never_replaces_an_entry_the_model_still_holds() {
    let manager = Store::for_test().await;
    let session_id = manager
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create");
    let taken = format!("shell_execute_{}_1", short_call_id("call-1"));
    manager
        .save_scratchpad_entry(session_id, &taken, "an earlier turn's output")
        .await
        .expect("the earlier spill");

    let large_text = "y".repeat(MAX_INLINE_RESULT_BYTES + 1000);
    let assistant_msg =
        make_assistant_message(vec![("call-1", "shell_execute", serde_json::json!({}))]);
    let mut results = vec![ContentBlock::ToolResult {
        tool_use_id: "call-1".to_string(),
        content: vec![ToolResultContent::Text {
            text: large_text.clone(),
        }],
        is_error: false,
        display: None,
    }];
    persist_oversized_results(
        &manager,
        session_id,
        &assistant_msg,
        &mut results,
        &std::collections::HashMap::new(),
    )
    .await
    .expect("persist");

    assert_eq!(
        manager
            .load_scratchpad_entry(session_id, &taken)
            .await
            .expect("load"),
        Some("an earlier turn's output".to_string()),
        "the handle the model holds still reads what it read"
    );
    let renamed = format!("{taken}_2");
    assert_eq!(
        manager
            .load_scratchpad_entry(session_id, &renamed)
            .await
            .expect("load"),
        Some(large_text),
        "the new spill took the next free name"
    );
    let text = ContentBlock::tool_result_text_content(match &results[0] {
        ContentBlock::ToolResult { content, .. } => content,
        other => panic!("{other:?}"),
    });
    assert!(text.contains(&format!("name=\"{renamed}\"")), "{text}");
}

/// The read tool's reply is what the dispatcher records as sized, and the spill pass must then
/// leave it alone however large: spilling it again would hand the model a 2 KB preview of what
/// it had just asked for, and a fresh copy of the entry in the store every time.
#[tokio::test]
async fn a_read_back_of_a_spilled_output_stays_inline() {
    let store = Store::for_test().await;
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create");
    let whole = "line of a large file\n".repeat(5000);
    store
        .save_scratchpad_entry(session_id, "big", &whole)
        .await
        .expect("save");

    let tool = ScratchpadReadTool {
        gauge: ContextGauge {
            used: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
            overhead: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
            window: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(200_000)),
            reserved: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
            ceiling_percent: 80,
            auto_compact: true,
        },
        store: store.clone(),
        parent_session_id: None,
        inherited_names: Vec::new(),
        site: crate::session::ToolSite::for_test().with_session_id(session_id_for_test(session_id)),
    };
    let output = tool
        .execute(
            serde_json::json!({"name": "big"}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("execute");
    assert_eq!(output.spill_hint, SpillHint::sized_to_context());
    let reply = output.text_content();
    assert!(
        reply.len() > MAX_INLINE_RESULT_BYTES,
        "the fixture must exceed the bound"
    );

    let assistant_message = make_assistant_message(vec![(
        "call-1",
        "scratchpad_read",
        serde_json::json!({"name": "big"}),
    )]);
    let mut results = vec![ContentBlock::ToolResult {
        tool_use_id: "call-1".to_string(),
        content: vec![ToolResultContent::Text {
            text: reply.clone(),
        }],
        is_error: false,
        display: None,
    }];
    let hints =
        std::collections::HashMap::from([("call-1".to_string(), SpillHint::sized_to_context())]);
    persist_oversized_results(&store, session_id, &assistant_message, &mut results, &hints)
        .await
        .expect("persist");

    let ContentBlock::ToolResult { content, .. } = &results[0] else {
        panic!("expected a tool result");
    };
    assert_eq!(
        ContentBlock::tool_result_text_content(content),
        reply,
        "the whole read reaches the model as the tool returned it"
    );
    let entries = store
        .list_scratchpad_entries(session_id)
        .await
        .expect("list");
    assert_eq!(
        entries
            .iter()
            .map(|entry| entry.name.as_str())
            .collect::<Vec<_>>(),
        vec!["big"],
        "nothing was spilled a second time"
    );
}

/// A read the model sized to the whole entry is cut to the room under the compaction
/// threshold, charged to the reservation so the next read in the round gets what is left, and
/// never cut below the bound every other tool returns inline.
#[tokio::test]
async fn a_whole_read_is_cut_to_the_headroom_and_says_where_to_continue() {
    use std::sync::{Arc, atomic::AtomicU64};

    let store = Store::for_test().await;
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create");
    // Lines of 99 digits, which the bound counts one token each and a lone newline as none,
    // so a grant reads in bytes; each line spells its own number so a window is checked by
    // its content and not only by its count.
    let line = |number: usize| format!("{number:0>99}");
    let whole: String = (1..=3000)
        .map(|number| format!("{}\n", line(number)))
        .collect();
    store
        .save_scratchpad_entry(session_id, "big", &whole)
        .await
        .expect("save");
    // 80% of 200k is 160k; 100k used leaves 60k tokens: 606 whole lines and six digits of
    // the next.
    let reserved = Arc::new(AtomicU64::new(0));
    let tool = ScratchpadReadTool {
        gauge: ContextGauge {
            used: Arc::new(AtomicU64::new(100_000)),
            overhead: Arc::new(AtomicU64::new(0)),
            window: Arc::new(AtomicU64::new(200_000)),
            reserved: Arc::clone(&reserved),
            ceiling_percent: 80,
            auto_compact: true,
        },
        store: store.clone(),
        parent_session_id: None,
        inherited_names: Vec::new(),
        site: crate::session::ToolSite::for_test().with_session_id(session_id_for_test(session_id)),
    };
    let read = |input: serde_json::Value| {
        let tool = &tool;
        async move {
            tool.execute(
                input,
                crate::ToolContext::for_test(CancellationToken::new()),
            )
            .await
            .expect("execute")
            .text_content()
        }
    };

    let first = read(serde_json::json!({"name": "big"})).await;
    let (body, notice) = first
        .rsplit_once("\n\n")
        .expect("a notice follows the lines");
    assert_eq!(
        notice,
        "(showing lines 1-606 of 3000, cut to what fits in the context window now; continue \
             from line 607)"
    );
    // The grant ended six digits into line 607, and the cut moved back to the end of the line
    // before it rather than sending a partial line; the six digits are still charged.
    assert_eq!(body.lines().count(), 606);
    assert_eq!(body.lines().last(), Some(line(606).as_str()));
    assert_eq!(reserved.load(std::sync::atomic::Ordering::Relaxed), 60_000);

    // The headroom is spent, so the second read gets the inline bound and no more: the same
    // as any other tool's result, which the spill pass would have cut there.
    let second = read(serde_json::json!({"name": "big", "start": 607})).await;
    let (body, notice) = second
        .rsplit_once("\n\n")
        .expect("a notice follows the lines");
    assert!(body.starts_with(&line(607)), "{}", &body[..120]);
    assert_eq!(
        notice,
        "(showing lines 607-906 of 3000, cut to what fits in the context window now; \
             continue from line 907)"
    );

    // A read that fits says nothing about cutting.
    let third = read(serde_json::json!({"name": "big", "start": 2991, "end": 3000})).await;
    assert!(
        third.ends_with("(showing lines 2991-3000 of 3000)"),
        "{}",
        &third[third.len() - 100..]
    );
}

/// A window Meka does not know sizes nothing, so the read bounds itself where the spill pass
/// would bound any other tool's result, and on a line, so the model continues from one it has
/// not seen. Marked as sized because the tool did the bounding: left to the spill pass, the
/// notice after the lines would carry the reply over the bound and a read of a spill would be
/// spilled again.
#[tokio::test]
async fn a_read_on_an_unknown_window_is_bounded_like_any_other_result() {
    let store = Store::for_test().await;
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create");
    store
        .save_scratchpad_entry(
            session_id,
            "big",
            &format!("{}\n", "7".repeat(99)).repeat(1000),
        )
        .await
        .expect("save");
    let tool = ScratchpadReadTool {
        gauge: ContextGauge::for_test(),
        store,
        parent_session_id: None,
        inherited_names: Vec::new(),
        site: crate::session::ToolSite::for_test().with_session_id(session_id_for_test(session_id)),
    };
    let output = tool
        .execute(
            serde_json::json!({"name": "big"}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("execute");
    assert_eq!(output.spill_hint, SpillHint::sized_to_context());
    let text = output.text_content();
    let (body, notice) = text
        .rsplit_once("\n\n")
        .expect("a notice follows the lines");
    assert_eq!(
        notice,
        "(showing lines 1-300 of 1000, cut to what fits in the context window now; continue \
             from line 301)"
    );
    // 300 whole lines of 100 bytes, less the newline the cut moved back to.
    assert_eq!(body.len(), MAX_INLINE_RESULT_BYTES - 1);
    assert_eq!(body.lines().count(), 300);
}

/// Only the line-range path is sized: a search is bounded by its match cap, reserves nothing,
/// and so must keep spilling when a few enormous lines match.
#[tokio::test]
async fn a_regex_search_of_an_entry_is_not_sized() {
    let store = Store::for_test().await;
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create");
    store
        .save_scratchpad_entry(session_id, "data", "alpha\nbeta\n")
        .await
        .expect("save");
    let tool = ScratchpadReadTool {
        gauge: ContextGauge::for_test(),
        store,
        parent_session_id: None,
        inherited_names: Vec::new(),
        site: crate::session::ToolSite::for_test().with_session_id(session_id_for_test(session_id)),
    };
    let output = tool
        .execute(
            serde_json::json!({"name": "data", "regex": "alp"}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("execute");
    assert_eq!(output.spill_hint, SpillHint::default());
}

/// The counter restarts on every call, so a name built from it alone repeats across turns, and
/// `save_scratchpad_entry` is `INSERT OR REPLACE`, so the later spill would silently destroy
/// the earlier one while the model still held the first handle.
#[tokio::test]
async fn spilled_outputs_from_different_calls_do_not_overwrite_each_other() {
    let manager = Store::for_test().await;
    let session_id = manager
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create");

    let mut names = Vec::new();
    for (call_id, body) in [("call-turn1", 'a'), ("call-turn3", 'b')] {
        let text = body.to_string().repeat(MAX_INLINE_RESULT_BYTES + 100);
        let assistant_msg =
            make_assistant_message(vec![(call_id, "shell_execute", serde_json::json!({}))]);
        let mut results = vec![ContentBlock::ToolResult {
            tool_use_id: call_id.to_string(),
            content: vec![ToolResultContent::Text { text: text.clone() }],
            is_error: false,
            display: None,
        }];
        persist_oversized_results(
            &manager,
            session_id,
            &assistant_msg,
            &mut results,
            &std::collections::HashMap::new(),
        )
        .await
        .expect("persist");
        names.push((format!("shell_execute_{}_1", short_call_id(call_id)), text));
    }

    assert_ne!(names[0].0, names[1].0, "two calls must not share a name");
    for (name, expected) in &names {
        assert_eq!(
            manager
                .load_scratchpad_entry(session_id, name)
                .await
                .expect("load"),
            Some(expected.clone()),
            "entry {name} was overwritten"
        );
    }
}

#[tokio::test]
async fn persist_oversized_results_leaves_small_text() {
    let manager = Store::for_test().await;
    let session_id = manager
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create");

    let small_text = "hello world".to_string();
    let assistant_msg =
        make_assistant_message(vec![("call-1", "shell_execute", serde_json::json!({}))]);
    let mut results = vec![ContentBlock::ToolResult {
        tool_use_id: "call-1".to_string(),
        content: vec![ToolResultContent::Text {
            text: small_text.clone(),
        }],
        is_error: false,
        display: None,
    }];

    persist_oversized_results(
        &manager,
        session_id,
        &assistant_msg,
        &mut results,
        &std::collections::HashMap::new(),
    )
    .await
    .expect("persist");

    if let ContentBlock::ToolResult { content, .. } = &results[0] {
        assert_eq!(ContentBlock::tool_result_text_content(content), small_text);
    }
}

// -- save_explicit_scratchpad_results --

#[tokio::test]
async fn explicit_scratchpad_save() {
    let manager = Store::for_test().await;
    let session_id = manager
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create");

    let assistant_msg = make_assistant_message(vec![(
        "call-1",
        "shell_execute",
        serde_json::json!({"command": "echo hi", "scratchpad": "cmd_output"}),
    )]);

    let note = ToolResultContent::HarnessNote {
        note: "Sent but not declared in this tool's schema: verbose.".to_string(),
    };
    let mut results = vec![ContentBlock::ToolResult {
        tool_use_id: "call-1".to_string(),
        content: vec![
            ToolResultContent::Text {
                text: "hi\n".to_string(),
            },
            note.clone(),
        ],
        is_error: false,
        display: None,
    }];

    save_explicit_scratchpad_results(&manager, session_id, &[], &[], &assistant_msg, &mut results)
        .await
        .expect("save");

    // The output is replaced with a reference, and the note about the call stays with it.
    let ContentBlock::ToolResult { content, .. } = &results[0] else {
        panic!("a result: {results:?}");
    };
    let text = ContentBlock::tool_result_text_content(&content[..1]);
    assert!(text.contains("cmd_output"));
    assert!(text.contains("scratchpad_read"));
    assert!(!text.contains("hi\n"));
    assert_eq!(content[1..], [note]);

    // Content should be in the DB
    let loaded = manager
        .load_scratchpad_entry(session_id, "cmd_output")
        .await
        .expect("load");
    assert_eq!(loaded, Some("hi\n".to_string()));
}

/// The universal `scratchpad` parameter is the eighth write door for an inherited name, and
/// unguarded it would let a worker shadow the parent's entry with a local row of the same name.
#[tokio::test]
async fn an_explicit_save_under_an_inherited_name_writes_nothing_and_says_why() {
    let manager = Store::for_test().await;
    let session_id = manager
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create");
    let assistant_msg = make_assistant_message(vec![(
        "call-1",
        "shell_execute",
        serde_json::json!({"command": "make", "scratchpad": "build_log"}),
    )]);
    let mut results = vec![ContentBlock::ToolResult {
        tool_use_id: "call-1".to_string(),
        content: vec![ToolResultContent::Text {
            text: "the worker's own output".to_string(),
        }],
        is_error: false,
        display: None,
    }];

    save_explicit_scratchpad_results(
        &manager,
        session_id,
        &["build_log".to_string()],
        &[],
        &assistant_msg,
        &mut results,
    )
    .await
    .expect("no error: the result is delivered inline");

    assert_eq!(
        manager
            .load_scratchpad_entry(session_id, "build_log")
            .await
            .expect("load"),
        None,
        "no local row may shadow the inherited entry"
    );
    let ContentBlock::ToolResult { content, .. } = &results[0] else {
        panic!("a tool result");
    };
    let text = ContentBlock::tool_result_text_content(content);
    assert!(text.contains("the worker's own output"), "{text}");
    assert!(text.contains("inherited read-only"), "{text}");
}

/// A word about the call stays inline whatever it asked, while a command's failure is its
/// output and goes to the entry; which is which is the dispatcher's call, handed in.
#[tokio::test]
async fn a_word_about_the_call_stays_inline_under_a_redirect_and_a_commands_failure_does_not() {
    let manager = Store::for_test().await;
    let session_id = manager
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create");
    let assistant_msg = make_assistant_message(vec![
        (
            "call-1",
            "file_read",
            serde_json::json!({"path": "/etc/shadow", "scratchpad": "refused"}),
        ),
        (
            "call-2",
            "shell_execute",
            serde_json::json!({"command": "make", "scratchpad": "build"}),
        ),
    ]);
    let failed = |id: &str, text: &str| ContentBlock::ToolResult {
        tool_use_id: id.to_string(),
        content: vec![ToolResultContent::Text {
            text: text.to_string(),
        }],
        is_error: true,
        display: None,
    };
    let mut results = vec![
        failed(
            "call-1",
            "Tool error: '/etc/shadow' resolves outside the readable directories",
        ),
        failed("call-2", "make: *** No rule\nExit code: 2"),
    ];

    save_explicit_scratchpad_results(
        &manager,
        session_id,
        &[],
        &["call-1".to_string()],
        &assistant_msg,
        &mut results,
    )
    .await
    .expect("save");

    let text = |index: usize| match &results[index] {
        ContentBlock::ToolResult { content, .. } => ContentBlock::tool_result_text_content(content),
        other => panic!("a tool result: {other:?}"),
    };
    assert!(text(0).contains("resolves outside"), "{}", text(0));
    assert_eq!(
        manager
            .load_scratchpad_entry(session_id, "refused")
            .await
            .expect("load"),
        None,
        "Meka's own refusal is not saved"
    );
    assert!(
        text(1).contains("scratchpad_read") && !text(1).contains("No rule"),
        "{}",
        text(1)
    );
    assert_eq!(
        manager
            .load_scratchpad_entry(session_id, "build")
            .await
            .expect("load")
            .as_deref(),
        Some("make: *** No rule\nExit code: 2"),
        "a command's own failure is the tool's output"
    );
}

#[tokio::test]
async fn explicit_scratchpad_not_requested() {
    let manager = Store::for_test().await;
    let session_id = manager
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create");

    let assistant_msg = make_assistant_message(vec![(
        "call-1",
        "shell_execute",
        serde_json::json!({"command": "echo hi"}),
    )]);

    let mut results = vec![ContentBlock::ToolResult {
        tool_use_id: "call-1".to_string(),
        content: vec![ToolResultContent::Text {
            text: "hi\n".to_string(),
        }],
        is_error: false,
        display: None,
    }];

    save_explicit_scratchpad_results(&manager, session_id, &[], &[], &assistant_msg, &mut results)
        .await
        .expect("save");

    // Result should be unchanged
    if let ContentBlock::ToolResult { content, .. } = &results[0] {
        assert_eq!(ContentBlock::tool_result_text_content(content), "hi\n");
    }
}

#[tokio::test]
async fn explicit_scratchpad_ignores_non_scratchpad_keys() {
    // When a tool uses `from_scratchpad` (an input-source parameter) rather than `scratchpad`
    // (the output-destination convention), the agent-layer save must not touch the
    // pre-existing scratchpad entry.
    let manager = Store::for_test().await;
    let session_id = manager
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create");

    manager
        .save_scratchpad_entry(session_id, "img", "original base64 data")
        .await
        .expect("seed");

    let assistant_msg = make_assistant_message(vec![(
        "call-1",
        "image_render",
        serde_json::json!({"from_scratchpad": "img"}),
    )]);

    let mut results = vec![ContentBlock::ToolResult {
        tool_use_id: "call-1".to_string(),
        content: vec![ToolResultContent::Text {
            text: "[Image rendered from scratchpad \"img\"]".to_string(),
        }],
        is_error: false,
        display: None,
    }];

    save_explicit_scratchpad_results(&manager, session_id, &[], &[], &assistant_msg, &mut results)
        .await
        .expect("save");

    // Pre-existing scratchpad entry should be untouched.
    let loaded = manager
        .load_scratchpad_entry(session_id, "img")
        .await
        .expect("load");
    assert_eq!(loaded.as_deref(), Some("original base64 data"));

    // Result content should also be unchanged (no rewriting to a reference).
    if let ContentBlock::ToolResult { content, .. } = &results[0] {
        assert_eq!(
            ContentBlock::tool_result_text_content(content),
            "[Image rendered from scratchpad \"img\"]"
        );
    }
}

// -- scratchpad_write --

#[tokio::test]
async fn scratchpad_write_stores_an_entry() {
    let manager = Store::for_test().await;
    let session_id = manager
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create");

    let tool = ScratchpadWriteTool {
        store: manager.clone(),
        inherited_names: Vec::new(),
        site: crate::session::ToolSite::for_test().with_session_id(session_id_for_test(session_id)),
    };

    let result = tool
        .execute(
            serde_json::json!({"name": "greeting", "content": "hello world"}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("execute");

    assert!(!result.is_error);
    assert!(result.text_content().contains("greeting"));

    let loaded = manager
        .load_scratchpad_entry(session_id, "greeting")
        .await
        .expect("load");
    assert_eq!(loaded, Some("hello world".to_string()));
}

#[tokio::test]
async fn scratchpad_write_overwrites() {
    let manager = Store::for_test().await;
    let session_id = manager
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create");

    manager
        .save_scratchpad_entry(session_id, "notes", "old content")
        .await
        .expect("save");

    let tool = ScratchpadWriteTool {
        store: manager.clone(),
        inherited_names: Vec::new(),
        site: crate::session::ToolSite::for_test().with_session_id(session_id_for_test(session_id)),
    };

    tool.execute(
        serde_json::json!({"name": "notes", "content": "new content"}),
        crate::ToolContext::for_test(CancellationToken::new()),
    )
    .await
    .expect("execute");

    let loaded = manager
        .load_scratchpad_entry(session_id, "notes")
        .await
        .expect("load");
    assert_eq!(loaded, Some("new content".to_string()));
}

// -- scratchpad_read --

#[tokio::test]
async fn scratchpad_read_returns_the_stored_entry() {
    let manager = Store::for_test().await;
    let session_id = manager
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create");

    manager
        .save_scratchpad_entry(session_id, "data", "line1\nline2\nline3\n")
        .await
        .expect("save");

    let tool = ScratchpadReadTool {
        gauge: ContextGauge::for_test(),
        store: manager,
        parent_session_id: None,
        inherited_names: Vec::new(),
        site: crate::session::ToolSite::for_test().with_session_id(session_id_for_test(session_id)),
    };

    let result = tool
        .execute(
            serde_json::json!({"name": "data"}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("execute");

    assert!(!result.is_error);
    let text = result.text_content();
    assert!(text.contains("line1"));
    assert!(text.contains("line3"));
}

#[tokio::test]
async fn a_read_returns_the_lines_from_start_to_end_inclusive() {
    let manager = Store::for_test().await;
    let session_id = manager
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create");

    manager
        .save_scratchpad_entry(session_id, "abc", "one\ntwo\nthree\nfour\nfive\n")
        .await
        .expect("save");

    let tool = ScratchpadReadTool {
        gauge: ContextGauge::for_test(),
        store: manager,
        parent_session_id: None,
        inherited_names: Vec::new(),
        site: crate::session::ToolSite::for_test().with_session_id(session_id_for_test(session_id)),
    };

    let result = tool
        .execute(
            serde_json::json!({"name": "abc", "start": 2, "end": 4}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("execute");

    assert_eq!(
        result.text_content(),
        "two\nthree\nfour\n\n(showing lines 2-4 of 5; continue from line 5)"
    );
}

/// The line numbers a regex search reports are the line numbers a range read takes: the round
/// trip from a match to the lines around it is the reason both are counted from 1.
#[tokio::test]
async fn a_regex_match_reads_back_by_its_line_number() {
    let manager = Store::for_test().await;
    let session_id = manager
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create");
    manager
        .save_scratchpad_entry(session_id, "haystack", "alpha\nbeta\nneedle here\ndelta")
        .await
        .expect("save");
    let tool = ScratchpadReadTool {
        gauge: ContextGauge::for_test(),
        store: manager,
        parent_session_id: None,
        inherited_names: Vec::new(),
        site: crate::session::ToolSite::for_test().with_session_id(session_id_for_test(session_id)),
    };

    let found = tool
        .execute(
            serde_json::json!({"name": "haystack", "regex": "needle"}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("search");
    assert_eq!(found.text_content(), "3:needle here");

    let read = tool
        .execute(
            serde_json::json!({"name": "haystack", "start": 3, "end": 3}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("read");
    assert_eq!(
        read.text_content(),
        "needle here\n\n(showing lines 3-3 of 4; continue from line 4)"
    );
}

/// A single line larger than what fits cannot be paged by line. The reply carries its head,
/// cut on a character boundary, and says how big the line is and how to get at the rest,
/// rather than returning nothing or a slice ending inside a character.
#[tokio::test]
async fn a_line_larger_than_what_fits_is_cut_on_a_character_boundary_and_says_so() {
    let manager = Store::for_test().await;
    let session_id = manager
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create");
    // One byte and then three-byte characters, so the inline bound falls inside one of them.
    let blob = format!("a{}\nnext\n", "€".repeat(14_000));
    manager
        .save_scratchpad_entry(session_id, "blob", &blob)
        .await
        .expect("save");
    let tool = ScratchpadReadTool {
        gauge: ContextGauge::for_test(),
        store: manager,
        parent_session_id: None,
        inherited_names: Vec::new(),
        site: crate::session::ToolSite::for_test().with_session_id(session_id_for_test(session_id)),
    };

    let output = tool
        .execute(
            serde_json::json!({"name": "blob"}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("execute");
    let text = output.text_content();
    let (body, notice) = text.rsplit_once("\n\n").expect("a notice follows the line");
    assert_eq!(body.len(), MAX_INLINE_RESULT_BYTES - 2, "{}", &body[..20]);
    assert!(body.ends_with('€'), "{}", &body[body.len() - 12..]);
    assert!(
        notice.starts_with("(line 1 is ")
            && notice.contains(" and does not fit in the context window; showing its first ")
            && notice.ends_with("with scratchpad_save_file and cut it with the shell)"),
        "{notice}"
    );
    assert_eq!(output.spill_hint, SpillHint::sized_to_context());
}

/// A grant that ends exactly where a line ends holds that line whole: the newline at its edge
/// is the boundary. Searching for one only inside the grant would report the line as too large
/// to fit while showing all of it.
#[tokio::test]
async fn a_grant_that_ends_exactly_at_a_line_end_keeps_the_line_whole() {
    let manager = Store::for_test().await;
    let session_id = manager
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create");
    // The first line is exactly the inline bound, which is the grant on an unknown window.
    let entry = format!("{}\nnext\n", "7".repeat(MAX_INLINE_RESULT_BYTES));
    manager
        .save_scratchpad_entry(session_id, "edge", &entry)
        .await
        .expect("save");
    let tool = ScratchpadReadTool {
        gauge: ContextGauge::for_test(),
        store: manager,
        parent_session_id: None,
        inherited_names: Vec::new(),
        site: crate::session::ToolSite::for_test().with_session_id(session_id_for_test(session_id)),
    };

    let output = tool
        .execute(
            serde_json::json!({"name": "edge"}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("execute");
    let text = output.text_content();
    let (body, notice) = text.rsplit_once("\n\n").expect("a notice follows the line");
    assert_eq!(body.len(), MAX_INLINE_RESULT_BYTES);
    assert_eq!(
        notice,
        "(showing lines 1-1 of 2, cut to what fits in the context window now; continue from \
             line 2)"
    );
}

/// A malformed range is refused before the entry is looked at, regex or not, as `file_read`
/// refuses one ahead of its I/O: one rule at one door for both tools.
#[tokio::test]
async fn a_malformed_range_is_refused_even_with_a_regex() {
    let manager = Store::for_test().await;
    let session_id = manager
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create");
    let tool = ScratchpadReadTool {
        gauge: ContextGauge::for_test(),
        store: manager,
        parent_session_id: None,
        inherited_names: Vec::new(),
        site: crate::session::ToolSite::for_test().with_session_id(session_id_for_test(session_id)),
    };

    let error = tool
        .execute(
            serde_json::json!({"name": "absent", "regex": "x", "start": 0}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect_err("a start of 0 is refused before the entry is loaded");
    assert!(
        error
            .to_string()
            .contains("'start' must be a line number counted from 1, got 0"),
        "{error}"
    );
}

/// A `start` past the last line, and an entry with no lines at all, are said in so many
/// words: nothing would read as an empty entry, a different fact.
#[tokio::test]
async fn a_start_past_the_end_of_an_entry_says_so() {
    let manager = Store::for_test().await;
    let session_id = manager
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create");
    manager
        .save_scratchpad_entry(session_id, "short", "one\ntwo\n")
        .await
        .expect("save");
    manager
        .save_scratchpad_entry(session_id, "empty", "")
        .await
        .expect("save");
    let tool = ScratchpadReadTool {
        gauge: ContextGauge::for_test(),
        store: manager,
        parent_session_id: None,
        inherited_names: Vec::new(),
        site: crate::session::ToolSite::for_test().with_session_id(session_id_for_test(session_id)),
    };

    let past = tool
        .execute(
            serde_json::json!({"name": "short", "start": 5}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("execute");
    assert_eq!(
        past.text_content(),
        "(no lines: start 5 is past the end of entry 'short', which has 2 lines)"
    );

    let empty = tool
        .execute(
            serde_json::json!({"name": "empty"}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("execute");
    assert_eq!(
        empty.text_content(),
        "(no lines: start 1 is past the end of entry 'empty', which has 0 lines)"
    );
}

#[tokio::test]
async fn scratchpad_read_search_mode() {
    let manager = Store::for_test().await;
    let session_id = manager
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create");

    manager
        .save_scratchpad_entry(
            session_id,
            "fruits",
            "apple\nbanana\napricot\ncherry\navocado\n",
        )
        .await
        .expect("save");

    let tool = ScratchpadReadTool {
        gauge: ContextGauge::for_test(),
        store: manager,
        parent_session_id: None,
        inherited_names: Vec::new(),
        site: crate::session::ToolSite::for_test().with_session_id(session_id_for_test(session_id)),
    };

    let result = tool
        .execute(
            serde_json::json!({"name": "fruits", "regex": "^a"}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("execute");

    let text = result.text_content();
    assert!(text.contains("1:apple"));
    assert!(text.contains("3:apricot"));
    assert!(text.contains("5:avocado"));
    assert!(!text.contains("banana"));
}

#[tokio::test]
async fn scratchpad_read_not_found() {
    let manager = Store::for_test().await;
    let session_id = manager
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create");

    let tool = ScratchpadReadTool {
        gauge: ContextGauge::for_test(),
        store: manager,
        parent_session_id: None,
        inherited_names: Vec::new(),
        site: crate::session::ToolSite::for_test().with_session_id(session_id_for_test(session_id)),
    };

    let result = tool.execute(
        serde_json::json!({"name": "nonexistent"}),
        crate::ToolContext::for_test(CancellationToken::new()),
    );
    assert!(result.await.is_err());
}

// -- scratchpad_edit --

#[tokio::test]
async fn scratchpad_edit_overwrite() {
    let manager = Store::for_test().await;
    let session_id = manager
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create");

    manager
        .save_scratchpad_entry(session_id, "doc", "old content")
        .await
        .expect("save");

    let tool = ScratchpadEditTool {
        store: manager.clone(),
        inherited_names: Vec::new(),
        site: crate::session::ToolSite::for_test().with_session_id(session_id_for_test(session_id)),
    };

    let result = tool
        .execute(
            serde_json::json!({"name": "doc", "content": "new content"}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("execute");

    assert!(!result.is_error);
    assert!(result.text_content().contains("overwritten"));

    let loaded = manager
        .load_scratchpad_entry(session_id, "doc")
        .await
        .expect("load");
    assert_eq!(loaded, Some("new content".to_string()));
}

#[tokio::test]
async fn scratchpad_edit_replacement() {
    let manager = Store::for_test().await;
    let session_id = manager
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create");

    manager
        .save_scratchpad_entry(session_id, "doc", "hello world hello")
        .await
        .expect("save");

    let tool = ScratchpadEditTool {
        store: manager.clone(),
        inherited_names: Vec::new(),
        site: crate::session::ToolSite::for_test().with_session_id(session_id_for_test(session_id)),
    };

    let result = tool
        .execute(
            serde_json::json!({"name": "doc", "old_string": "hello", "new_string": "hi"}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("execute");

    assert!(result.text_content().contains("1 occurrence(s)"));

    let loaded = manager
        .load_scratchpad_entry(session_id, "doc")
        .await
        .expect("load");
    assert_eq!(loaded, Some("hi world hello".to_string()));
}

#[tokio::test]
async fn scratchpad_edit_replace_all() {
    let manager = Store::for_test().await;
    let session_id = manager
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create");

    manager
        .save_scratchpad_entry(session_id, "doc", "foo bar foo baz foo")
        .await
        .expect("save");

    let tool = ScratchpadEditTool {
        store: manager.clone(),
        inherited_names: Vec::new(),
        site: crate::session::ToolSite::for_test().with_session_id(session_id_for_test(session_id)),
    };

    let result = tool
        .execute(
            serde_json::json!({
                "name": "doc",
                "old_string": "foo",
                "new_string": "qux",
                "replace_all": true
            }),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("execute");

    assert!(result.text_content().contains("3 occurrence(s)"));

    let loaded = manager
        .load_scratchpad_entry(session_id, "doc")
        .await
        .expect("load");
    assert_eq!(loaded, Some("qux bar qux baz qux".to_string()));
}

/// One assistant message can carry two edits of one entry, and they run at once. Each reads
/// and writes the entry in one step, so the second applies to what the first wrote rather than
/// to the copy both started from.
#[tokio::test]
async fn two_edits_of_one_entry_at_once_both_land() {
    let store = Store::for_test().await;
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create");
    store
        .save_scratchpad_entry(session_id, "doc", "alpha beta")
        .await
        .expect("save");
    let tool = ScratchpadEditTool {
        store: store.clone(),
        inherited_names: Vec::new(),
        site: crate::session::ToolSite::for_test().with_session_id(session_id_for_test(session_id)),
    };
    let edit = |old_string: &str, new_string: &str| {
        tool.execute(
            serde_json::json!({"name": "doc", "old_string": old_string, "new_string": new_string}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
    };

    let (first, second) = tokio::join!(edit("alpha", "ALPHA"), edit("beta", "BETA"));
    assert!(!first.expect("first edit").is_error);
    assert!(!second.expect("second edit").is_error);

    let loaded = store
        .load_scratchpad_entry(session_id, "doc")
        .await
        .expect("load");
    assert_eq!(loaded.as_deref(), Some("ALPHA BETA"));
}

// -- scratchpad_list --

#[tokio::test]
async fn scratchpad_list_empty() {
    let manager = Store::for_test().await;
    let session_id = manager
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create");

    let tool = ScratchpadListTool {
        store: manager,
        parent_session_id: None,
        inherited_names: Vec::new(),
        site: crate::session::ToolSite::for_test().with_session_id(session_id_for_test(session_id)),
    };

    let result = tool
        .execute(
            serde_json::json!({}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("execute");

    assert!(result.text_content().contains("empty"));
}

#[tokio::test]
async fn scratchpad_list_with_entries() {
    let manager = Store::for_test().await;
    let session_id = manager
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create");

    manager
        .save_scratchpad_entry(session_id, "notes", "content one")
        .await
        .expect("save");
    manager
        .save_scratchpad_entry(session_id, "data", "content two")
        .await
        .expect("save");

    let tool = ScratchpadListTool {
        store: manager,
        parent_session_id: None,
        inherited_names: Vec::new(),
        site: crate::session::ToolSite::for_test().with_session_id(session_id_for_test(session_id)),
    };

    let result = tool
        .execute(
            serde_json::json!({}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("execute");

    let text = result.text_content();
    assert!(text.contains("notes"));
    assert!(text.contains("data"));
    assert!(text.contains("2 entries total"));
}

// -- scratchpad_delete --

#[tokio::test]
async fn scratchpad_delete_removes_the_entry() {
    let manager = Store::for_test().await;
    let session_id = manager
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create");

    manager
        .save_scratchpad_entry(session_id, "temp", "temp data")
        .await
        .expect("save");

    let tool = ScratchpadDeleteTool {
        store: manager.clone(),
        inherited_names: Vec::new(),
        site: crate::session::ToolSite::for_test().with_session_id(session_id_for_test(session_id)),
    };

    let result = tool
        .execute(
            serde_json::json!({"name": "temp"}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("execute");

    assert!(!result.is_error);
    assert!(result.text_content().contains("deleted"));

    let loaded = manager
        .load_scratchpad_entry(session_id, "temp")
        .await
        .expect("load");
    assert_eq!(loaded, None);
}

#[tokio::test]
async fn scratchpad_delete_not_found() {
    let manager = Store::for_test().await;
    let session_id = manager
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create");

    let tool = ScratchpadDeleteTool {
        store: manager,
        inherited_names: Vec::new(),
        site: crate::session::ToolSite::for_test().with_session_id(session_id_for_test(session_id)),
    };

    let result = tool
        .execute(
            serde_json::json!({"name": "nonexistent"}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("execute");

    assert!(result.is_error);
}

// -- sub-agent inheritance --

#[tokio::test]
async fn inherited_scratchpad_read_falls_back_to_parent() {
    let manager = Store::for_test().await;
    let parent = manager
        .create_session(None, "test-profile".to_string())
        .await
        .expect("parent");
    let child = manager
        .create_child_session_for_test(
            parent,
            None,
            Vec::new(),
            None,
            "read".to_string(),
            "test-profile".to_string(),
        )
        .await
        .expect("child")
        .0;

    manager
        .save_scratchpad_entry(parent, "captured", "parent payload")
        .await
        .expect("seed parent");

    let tool = ScratchpadReadTool {
        gauge: ContextGauge::for_test(),
        store: manager.clone(),
        parent_session_id: Some(parent),
        inherited_names: vec!["captured".to_string()],
        site: crate::session::ToolSite::for_test().with_session_id(session_id_for_test(child)),
    };

    let result = tool
        .execute(
            serde_json::json!({"name": "captured"}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("read inherited");

    assert!(!result.is_error);
    assert!(result.text_content().contains("parent payload"));
}

#[tokio::test]
async fn inherited_scratchpad_prefers_child_when_both_present() {
    let manager = Store::for_test().await;
    let parent = manager
        .create_session(None, "test-profile".to_string())
        .await
        .expect("parent");
    let child = manager
        .create_child_session_for_test(
            parent,
            None,
            Vec::new(),
            None,
            "read".to_string(),
            "test-profile".to_string(),
        )
        .await
        .expect("child")
        .0;

    manager
        .save_scratchpad_entry(parent, "shared", "parent value")
        .await
        .expect("seed parent");
    manager
        .save_scratchpad_entry(child, "shared", "child value")
        .await
        .expect("seed child");

    let tool = ScratchpadReadTool {
        gauge: ContextGauge::for_test(),
        store: manager,
        parent_session_id: Some(parent),
        inherited_names: vec!["shared".to_string()],
        site: crate::session::ToolSite::for_test().with_session_id(session_id_for_test(child)),
    };

    let result = tool
        .execute(
            serde_json::json!({"name": "shared"}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("read shadowed");

    assert!(result.text_content().contains("child value"));
}

#[tokio::test]
async fn inherited_scratchpad_read_blocks_names_not_in_allowlist() {
    let manager = Store::for_test().await;
    let parent = manager
        .create_session(None, "test-profile".to_string())
        .await
        .expect("parent");
    let child = manager
        .create_child_session_for_test(
            parent,
            None,
            Vec::new(),
            None,
            "read".to_string(),
            "test-profile".to_string(),
        )
        .await
        .expect("child")
        .0;

    manager
        .save_scratchpad_entry(parent, "secret", "do not leak")
        .await
        .expect("seed parent");

    // allowlist only mentions a different name; the parent's "secret" entry must stay
    // invisible.
    let tool = ScratchpadReadTool {
        gauge: ContextGauge::for_test(),
        store: manager,
        parent_session_id: Some(parent),
        inherited_names: vec!["unrelated".to_string()],
        site: crate::session::ToolSite::for_test().with_session_id(session_id_for_test(child)),
    };

    let result = tool
        .execute(
            serde_json::json!({"name": "secret"}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await;
    assert!(result.is_err(), "secret name must not be readable");
}

#[tokio::test]
async fn inherited_scratchpad_list_respects_allowlist() {
    let manager = Store::for_test().await;
    let parent = manager
        .create_session(None, "test-profile".to_string())
        .await
        .expect("parent");
    let child = manager
        .create_child_session_for_test(
            parent,
            None,
            Vec::new(),
            None,
            "read".to_string(),
            "test-profile".to_string(),
        )
        .await
        .expect("child")
        .0;

    manager
        .save_scratchpad_entry(parent, "shared_research", "p1")
        .await
        .expect("seed parent");
    manager
        .save_scratchpad_entry(parent, "private_note", "p2")
        .await
        .expect("seed parent");
    manager
        .save_scratchpad_entry(child, "own_note", "c1")
        .await
        .expect("seed child");

    let tool = ScratchpadListTool {
        store: manager,
        parent_session_id: Some(parent),
        inherited_names: vec!["shared_research".to_string()],
        site: crate::session::ToolSite::for_test().with_session_id(session_id_for_test(child)),
    };

    let result = tool
        .execute(
            serde_json::json!({}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("list");

    let text = result.text_content();
    assert!(text.contains("own_note"));
    assert!(text.contains("shared_research"));
    assert!(
        !text.contains("private_note"),
        "non-allowlisted parent entry must not appear, got: {text}"
    );
    // Unified-table contract: one Origin header, one totals line, no separate "inherited from
    // parent" section.
    assert_eq!(text.matches("Origin").count(), 1);
    assert!(text.contains("2 entries total"));
    assert!(!text.contains("inherited from parent"));
}

#[tokio::test]
async fn inherited_scratchpad_list_handles_child_only_when_empty_allowlist() {
    // When no inheritance is configured, the list has no extra section and no parent
    // enumeration.
    let manager = Store::for_test().await;
    let parent = manager
        .create_session(None, "test-profile".to_string())
        .await
        .expect("parent");
    let child = manager
        .create_child_session_for_test(
            parent,
            None,
            Vec::new(),
            None,
            "read".to_string(),
            "test-profile".to_string(),
        )
        .await
        .expect("child")
        .0;

    manager
        .save_scratchpad_entry(parent, "private", "do not leak")
        .await
        .expect("seed parent");

    let tool = ScratchpadListTool {
        store: manager,
        parent_session_id: None,
        inherited_names: Vec::new(),
        site: crate::session::ToolSite::for_test().with_session_id(session_id_for_test(child)),
    };

    let result = tool
        .execute(
            serde_json::json!({}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("list");

    let text = result.text_content();
    assert!(!text.contains("private"));
    assert!(!text.contains("(inherited"));
}

#[tokio::test]
async fn inherited_scratchpad_list_unified_table_has_origin_column() {
    let manager = Store::for_test().await;
    let parent = manager
        .create_session(None, "test-profile".to_string())
        .await
        .expect("parent");
    let child = manager
        .create_child_session_for_test(
            parent,
            None,
            Vec::new(),
            None,
            "read".to_string(),
            "test-profile".to_string(),
        )
        .await
        .expect("child")
        .0;

    manager
        .save_scratchpad_entry(parent, "build_log", "p")
        .await
        .expect("seed parent");
    manager
        .save_scratchpad_entry(child, "analysis", "c")
        .await
        .expect("seed child");

    let tool = ScratchpadListTool {
        store: manager,
        parent_session_id: Some(parent),
        inherited_names: vec!["build_log".to_string()],
        site: crate::session::ToolSite::for_test().with_session_id(session_id_for_test(child)),
    };

    let text = tool
        .execute(
            serde_json::json!({}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("list")
        .text_content();

    // Single header (not two sections) with the `Origin` column.
    assert_eq!(
        text.matches("Origin").count(),
        1,
        "expected one Origin header, got: {text}",
    );
    assert!(text.contains("analysis"));
    assert!(text.contains("own"));
    assert!(text.contains("build_log"));
    assert!(text.contains("inherited"));
    // No multi-section markers.
    assert!(!text.contains("inherited from parent"));
    assert!(!text.contains("inherited entries"));
    assert!(text.contains("2 entries total"));
}

#[tokio::test]
async fn inherited_scratchpad_write_is_rejected() {
    let manager = Store::for_test().await;
    let parent = manager
        .create_session(None, "test-profile".to_string())
        .await
        .expect("parent");
    let child = manager
        .create_child_session_for_test(
            parent,
            None,
            Vec::new(),
            None,
            "read".to_string(),
            "test-profile".to_string(),
        )
        .await
        .expect("child")
        .0;

    manager
        .save_scratchpad_entry(parent, "captured", "parent data")
        .await
        .expect("seed");

    let tool = ScratchpadWriteTool {
        store: manager.clone(),
        inherited_names: vec!["captured".to_string()],
        site: crate::session::ToolSite::for_test().with_session_id(session_id_for_test(child)),
    };
    let result = tool
        .execute(
            serde_json::json!({"name": "captured", "content": "child override"}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("execute");

    assert!(result.is_error, "write to inherited name must error");
    assert!(result.text_content().contains("inherited read-only"));
    // Parent untouched.
    assert_eq!(
        manager
            .load_scratchpad_entry(parent, "captured")
            .await
            .unwrap(),
        Some("parent data".to_string())
    );
    // No child shadow row created.
    assert_eq!(
        manager
            .load_scratchpad_entry(child, "captured")
            .await
            .unwrap(),
        None
    );
}

#[tokio::test]
async fn inherited_scratchpad_edit_is_rejected() {
    let manager = Store::for_test().await;
    let parent = manager
        .create_session(None, "test-profile".to_string())
        .await
        .expect("parent");
    let child = manager
        .create_child_session_for_test(
            parent,
            None,
            Vec::new(),
            None,
            "read".to_string(),
            "test-profile".to_string(),
        )
        .await
        .expect("child")
        .0;

    manager
        .save_scratchpad_entry(parent, "captured", "parent data")
        .await
        .expect("seed");

    let tool = ScratchpadEditTool {
        store: manager.clone(),
        inherited_names: vec!["captured".to_string()],
        site: crate::session::ToolSite::for_test().with_session_id(session_id_for_test(child)),
    };
    let result = tool
        .execute(
            serde_json::json!({"name": "captured", "content": "child override"}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("execute");

    assert!(result.is_error);
    assert!(result.text_content().contains("inherited read-only"));
    assert_eq!(
        manager
            .load_scratchpad_entry(parent, "captured")
            .await
            .unwrap(),
        Some("parent data".to_string())
    );
}

#[tokio::test]
async fn inherited_scratchpad_delete_is_rejected() {
    let manager = Store::for_test().await;
    let parent = manager
        .create_session(None, "test-profile".to_string())
        .await
        .expect("parent");
    let child = manager
        .create_child_session_for_test(
            parent,
            None,
            Vec::new(),
            None,
            "read".to_string(),
            "test-profile".to_string(),
        )
        .await
        .expect("child")
        .0;

    manager
        .save_scratchpad_entry(parent, "captured", "parent data")
        .await
        .expect("seed");

    let tool = ScratchpadDeleteTool {
        store: manager.clone(),
        inherited_names: vec!["captured".to_string()],
        site: crate::session::ToolSite::for_test().with_session_id(session_id_for_test(child)),
    };
    let result = tool
        .execute(
            serde_json::json!({"name": "captured"}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("execute");

    assert!(result.is_error);
    assert!(result.text_content().contains("inherited read-only"));
    assert_eq!(
        manager
            .load_scratchpad_entry(parent, "captured")
            .await
            .unwrap(),
        Some("parent data".to_string())
    );
}

#[tokio::test]
async fn write_to_unlisted_name_succeeds_without_touching_parent() {
    // Even when the parent has a same-named entry, if it isn't on the sub-agent's inherit
    // allowlist the child still writes its own independent row. (The block fires only on names
    // the parent actually granted; otherwise child sessions stay free to use any name.)
    // Parent's row is untouched.
    let manager = Store::for_test().await;
    let parent = manager
        .create_session(None, "test-profile".to_string())
        .await
        .expect("parent");
    let child = manager
        .create_child_session_for_test(
            parent,
            None,
            Vec::new(),
            None,
            "read".to_string(),
            "test-profile".to_string(),
        )
        .await
        .expect("child")
        .0;

    manager
        .save_scratchpad_entry(parent, "shared", "parent original")
        .await
        .expect("seed");

    let write_tool = ScratchpadWriteTool {
        store: manager.clone(),
        inherited_names: Vec::new(),
        site: crate::session::ToolSite::for_test().with_session_id(session_id_for_test(child)),
    };
    write_tool
        .execute(
            serde_json::json!({"name": "shared", "content": "child override"}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("write");

    // Parent copy untouched.
    assert_eq!(
        manager
            .load_scratchpad_entry(parent, "shared")
            .await
            .expect("load parent"),
        Some("parent original".to_string())
    );
    // Child copy now holds its own version.
    assert_eq!(
        manager
            .load_scratchpad_entry(child, "shared")
            .await
            .expect("load child"),
        Some("child override".to_string())
    );
}

// -- session isolation --

#[tokio::test]
async fn sessions_have_independent_scratchpads() {
    let manager = Store::for_test().await;
    let session1 = manager
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create");
    let session2 = manager
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create");

    manager
        .save_scratchpad_entry(session1, "shared_name", "session1 data")
        .await
        .expect("save");
    manager
        .save_scratchpad_entry(session2, "shared_name", "session2 data")
        .await
        .expect("save");

    let loaded1 = manager
        .load_scratchpad_entry(session1, "shared_name")
        .await
        .expect("load");
    let loaded2 = manager
        .load_scratchpad_entry(session2, "shared_name")
        .await
        .expect("load");

    assert_eq!(loaded1, Some("session1 data".to_string()));
    assert_eq!(loaded2, Some("session2 data".to_string()));
}

// -- session lifecycle --

#[tokio::test]
async fn delete_session_removes_scratchpad() {
    let manager = Store::for_test().await;
    let session_id = manager
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create");

    manager
        .save_scratchpad_entry(session_id, "data", "content")
        .await
        .expect("save");

    manager.delete_session(session_id).await.expect("delete");

    let outputs = manager
        .load_all_scratchpad_entries(session_id)
        .await
        .expect("load");
    assert!(outputs.is_empty());
}

#[tokio::test]
async fn clear_messages_removes_scratchpad() {
    let manager = Store::for_test().await;
    let session_id = manager
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create");

    manager
        .save_scratchpad_entry(session_id, "data", "content")
        .await
        .expect("save");

    manager.clear_messages(session_id).await.expect("clear");

    let outputs = manager
        .load_all_scratchpad_entries(session_id)
        .await
        .expect("load");
    assert!(outputs.is_empty());
    assert!(manager.session_exists(session_id).await.expect("exists"));
}

// -- integration --

#[tokio::test]
async fn write_edit_read_list_delete_integration() {
    let manager = Store::for_test().await;
    let session_id = manager
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create");
    let session_id = session_id_for_test(session_id);

    let write_tool = ScratchpadWriteTool {
        store: manager.clone(),
        inherited_names: Vec::new(),
        site: crate::session::ToolSite::for_test().with_session_id(session_id.clone()),
    };
    write_tool
        .execute(
            serde_json::json!({"name": "test", "content": "hello world"}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("write");

    let edit_tool = ScratchpadEditTool {
        store: manager.clone(),
        inherited_names: Vec::new(),
        site: crate::session::ToolSite::for_test().with_session_id(session_id.clone()),
    };
    edit_tool
        .execute(
            serde_json::json!({"name": "test", "old_string": "world", "new_string": "rust"}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("edit");

    let read_tool = ScratchpadReadTool {
        gauge: ContextGauge::for_test(),
        store: manager.clone(),
        parent_session_id: None,
        inherited_names: Vec::new(),
        site: crate::session::ToolSite::for_test().with_session_id(session_id.clone()),
    };
    let result = read_tool
        .execute(
            serde_json::json!({"name": "test"}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("read");
    assert!(result.text_content().contains("hello rust"));

    let list_tool = ScratchpadListTool {
        store: manager.clone(),
        parent_session_id: None,
        inherited_names: Vec::new(),
        site: crate::session::ToolSite::for_test().with_session_id(session_id.clone()),
    };
    let result = list_tool
        .execute(
            serde_json::json!({}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("list");
    assert!(result.text_content().contains("1 entries total"));

    let delete_tool = ScratchpadDeleteTool {
        store: manager.clone(),
        inherited_names: Vec::new(),
        site: crate::session::ToolSite::for_test().with_session_id(session_id.clone()),
    };
    delete_tool
        .execute(
            serde_json::json!({"name": "test"}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("delete");

    let result = list_tool
        .execute(
            serde_json::json!({}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("list");
    assert!(result.text_content().contains("empty"));
}

// -- scratchpad_load_file / scratchpad_save_file --

#[tokio::test]
async fn scratchpad_load_file_happy_path() {
    let manager = Store::for_test().await;
    let session_id = manager
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create");
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("input.txt");
    tokio::fs::write(&path, "hello scratchpad")
        .await
        .expect("write input");

    let tool = ScratchpadLoadFileTool {
        store: manager.clone(),
        inherited_names: Vec::new(),
        site: crate::session::ToolSite::for_test()
            .with_cwd(meka_base::workspace::cwd_for_test())
            .with_session_id(session_id_for_test(session_id)),
    };
    let result = tool
        .execute(
            serde_json::json!({"path": path.to_str().unwrap(), "name": "loaded"}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("load");

    assert!(!result.is_error, "got: {}", result.text_content());
    assert!(result.text_content().contains("Loaded 16 bytes"));
    let stored = manager
        .load_scratchpad_entry(session_id, "loaded")
        .await
        .expect("load_scratchpad_entry");
    assert_eq!(stored.as_deref(), Some("hello scratchpad"));
}

#[tokio::test]
async fn scratchpad_load_file_resolves_relative_path_against_cwd() {
    // A relative path resolves against the session cwd (like `file_read`), not the process
    // cwd, so `scratchpad_load_file` tracks `/cd`.
    let manager = Store::for_test().await;
    let session_id = manager
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create");
    let dir = tempfile::tempdir().expect("tempdir");
    tokio::fs::write(dir.path().join("rel.txt"), "relative contents")
        .await
        .expect("write input");
    let cwd = meka_base::workspace::SharedCwd::new(dir.path().to_path_buf());

    let tool = ScratchpadLoadFileTool {
        store: manager.clone(),
        inherited_names: Vec::new(),
        site: crate::session::ToolSite::for_test()
            .with_cwd(cwd)
            .with_session_id(session_id_for_test(session_id)),
    };
    let result = tool
        .execute(
            serde_json::json!({"path": "rel.txt", "name": "loaded"}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("load");

    assert!(!result.is_error, "got: {}", result.text_content());
    assert_eq!(
        manager
            .load_scratchpad_entry(session_id, "loaded")
            .await
            .expect("load_scratchpad_entry")
            .as_deref(),
        Some("relative contents"),
    );
}

/// A target that exists but cannot be stat'ed is refused without `force`. Read as absent, a
/// symlink loop at the path would be written over and the save reported as a plain success.
#[cfg(unix)]
#[tokio::test]
async fn a_target_that_cannot_be_read_is_not_treated_as_absent() {
    let manager = Store::for_test().await;
    let session_id = manager
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create");
    manager
        .save_scratchpad_entry(session_id, "report", "final analysis")
        .await
        .expect("seed");
    let dir = tempfile::tempdir().expect("tempdir");
    // A link to itself: `metadata` fails with ELOOP, which is neither "exists" nor "absent".
    std::os::unix::fs::symlink(dir.path().join("out.txt"), dir.path().join("out.txt"))
        .expect("symlink");
    let cwd = meka_base::workspace::SharedCwd::new(dir.path().to_path_buf());
    let tool = ScratchpadSaveFileTool {
        read_tracker: std::sync::Arc::new(tokio::sync::RwLock::new(
            std::collections::HashMap::new(),
        )),
        scope: meka_base::workspace::WriteScope::unconfined(),
        store: manager,
        parent_session_id: None,
        inherited_names: Vec::new(),
        site: crate::session::ToolSite::for_test()
            .with_cwd(cwd)
            .with_session_id(session_id_for_test(session_id)),
    };
    let result = tool
        .execute(
            serde_json::json!({"name": "report", "path": "out.txt"}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("the refusal is a tool error, not a failure");
    assert!(result.is_error, "got: {}", result.text_content());
    assert!(
        result.text_content().contains("could not be read"),
        "the refusal says why: {}",
        result.text_content()
    );
}

#[tokio::test]
async fn scratchpad_save_file_resolves_relative_path_against_cwd() {
    // A relative save path lands under the session cwd, not the process cwd.
    let manager = Store::for_test().await;
    let session_id = manager
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create");
    manager
        .save_scratchpad_entry(session_id, "report", "final analysis")
        .await
        .expect("seed");
    let dir = tempfile::tempdir().expect("tempdir");
    let cwd = meka_base::workspace::SharedCwd::new(dir.path().to_path_buf());

    let tool = ScratchpadSaveFileTool {
        read_tracker: std::sync::Arc::new(tokio::sync::RwLock::new(
            std::collections::HashMap::new(),
        )),
        scope: meka_base::workspace::WriteScope::unconfined(),
        store: manager,
        parent_session_id: None,
        inherited_names: Vec::new(),
        site: crate::session::ToolSite::for_test()
            .with_cwd(cwd)
            .with_session_id(session_id_for_test(session_id)),
    };
    let result = tool
        .execute(
            serde_json::json!({"name": "report", "path": "out.txt"}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("save");

    assert!(!result.is_error, "got: {}", result.text_content());
    let written = tokio::fs::read_to_string(dir.path().join("out.txt"))
        .await
        .expect("read back");
    assert_eq!(written, "final analysis");
}

/// `scratchpad_save_file` has to take the same per-path write lock `file_write` does.
///
/// Both are dispatched concurrently from one assistant message and both write through a temp
/// file derived from the target, so two calls naming one path with no lock in common could
/// interleave their write-then-rename and publish a spliced file. Asserted by holding the file
/// tool's lock and showing the save cannot proceed behind it.
#[tokio::test]
async fn scratchpad_save_file_contends_with_write_file_for_the_same_path() {
    let manager = Store::for_test().await;
    let session_id = manager
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create");
    manager
        .save_scratchpad_entry(session_id, "report", "final analysis")
        .await
        .expect("seed");
    let dir = tempfile::tempdir().expect("tempdir");
    let target = dir.path().join("out.txt");
    tokio::fs::write(&target, "existing")
        .await
        .expect("seed target");

    let tool = ScratchpadSaveFileTool {
        read_tracker: std::sync::Arc::new(tokio::sync::RwLock::new(
            std::collections::HashMap::new(),
        )),
        scope: meka_base::workspace::WriteScope::unconfined(),
        store: manager,
        parent_session_id: None,
        inherited_names: Vec::new(),
        site: crate::session::ToolSite::for_test()
            .with_cwd(meka_base::workspace::SharedCwd::new(
                dir.path().to_path_buf(),
            ))
            .with_session_id(session_id_for_test(session_id)),
    };

    // Whoever holds it, holds it against both tools: this is the lock `file_write` takes.
    let (_, held) = super::super::file::resolve_write_target(
        "file_write",
        &tool.site.cwd,
        &tool.scope,
        target.to_str().expect("path"),
        &CancellationToken::new(),
    )
    .await
    .expect("take the write lock");

    let blocked = tokio::time::timeout(
        std::time::Duration::from_millis(250),
        tool.execute(
            serde_json::json!({"name": "report", "path": "out.txt"}),
            crate::ToolContext::for_test(CancellationToken::new()),
        ),
    )
    .await;
    assert!(
        blocked.is_err(),
        "the save must wait behind a file_write holding the same path",
    );

    drop(held);
    // `force`, because the fixture seeded `out.txt` before taking the lock and saving over an
    // existing file is refused without it. What this test is about is the lock, not the
    // clobber.
    let result = tool
        .execute(
            serde_json::json!({"name": "report", "path": "out.txt", "force": true}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("save once the lock is free");
    assert!(!result.is_error, "got: {}", result.text_content());
    assert_eq!(
        tokio::fs::read_to_string(&target).await.expect("read back"),
        "final analysis",
    );
}

/// Saving over a file that already exists is refused, and the confirmation says what it
/// replaced when `force` allows it.
///
/// This tool reads as the scratchpad's `file_write`, so a path the model named by mistake must
/// not be gone with a success message on top of it.
#[tokio::test]
async fn scratchpad_save_file_refuses_to_replace_an_existing_file() {
    let manager = Store::for_test().await;
    let session_id = manager
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create");
    manager
        .save_scratchpad_entry(session_id, "report", "scratchpad bytes")
        .await
        .expect("seed");
    let dir = tempfile::tempdir().expect("tempdir");
    let target = dir.path().join("out.txt");
    tokio::fs::write(&target, "THE USER WROTE THIS")
        .await
        .expect("seed target");

    let tool = ScratchpadSaveFileTool {
        read_tracker: std::sync::Arc::new(tokio::sync::RwLock::new(
            std::collections::HashMap::new(),
        )),
        scope: meka_base::workspace::WriteScope::unconfined(),
        store: manager,
        parent_session_id: None,
        inherited_names: Vec::new(),
        site: crate::session::ToolSite::for_test()
            .with_cwd(meka_base::workspace::SharedCwd::new(
                dir.path().to_path_buf(),
            ))
            .with_session_id(session_id_for_test(session_id)),
    };

    let refused = tool
        .execute(
            serde_json::json!({"name": "report", "path": "out.txt"}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("a refusal is a result, not an error");
    assert!(refused.is_error, "got: {}", refused.text_content());
    assert!(
        refused.text_content().contains("already exists"),
        "got: {}",
        refused.text_content()
    );
    assert_eq!(
        tokio::fs::read_to_string(&target).await.expect("read"),
        "THE USER WROTE THIS",
        "the file must survive the refusal"
    );

    let forced = tool
        .execute(
            serde_json::json!({"name": "report", "path": "out.txt", "force": true}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("force writes");
    assert!(!forced.is_error, "got: {}", forced.text_content());
    assert!(
        forced.text_content().contains("replacing 19 bytes"),
        "the confirmation must say what it replaced: {}",
        forced.text_content()
    );
}

#[tokio::test]
async fn scratchpad_load_file_rejects_inherited_name() {
    let manager = Store::for_test().await;
    let parent = manager
        .create_session(None, "test-profile".to_string())
        .await
        .expect("parent");
    let child = manager
        .create_child_session_for_test(
            parent,
            None,
            Vec::new(),
            None,
            "read".to_string(),
            "test-profile".to_string(),
        )
        .await
        .expect("child")
        .0;
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("input.txt");
    tokio::fs::write(&path, "irrelevant")
        .await
        .expect("write input");

    let tool = ScratchpadLoadFileTool {
        store: manager.clone(),
        inherited_names: vec!["captured".to_string()],
        site: crate::session::ToolSite::for_test()
            .with_cwd(meka_base::workspace::cwd_for_test())
            .with_session_id(session_id_for_test(child)),
    };
    let result = tool
        .execute(
            serde_json::json!({"path": path.to_str().unwrap(), "name": "captured"}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("execute");

    assert!(result.is_error);
    assert!(result.text_content().contains("inherited read-only"));
    assert_eq!(
        manager
            .load_scratchpad_entry(child, "captured")
            .await
            .expect("load"),
        None,
        "no child shadow row should be created"
    );
}

#[tokio::test]
async fn scratchpad_load_file_rejects_image_with_mime() {
    let manager = Store::for_test().await;
    let session_id = manager
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create");
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("pic.png");
    // Minimal PNG signature + IHDR chunk bytes, enough for `infer` to fingerprint without
    // needing a syntactically valid image.
    let png_bytes: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, // PNG signature
        0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52, // IHDR chunk header
        0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, // 1x1 dimensions
        0x08, 0x00, 0x00, 0x00, 0x00, // depth, type, etc.
        0xFF, 0xFE, 0xFD, 0xFC, // CRC placeholder + body, non-UTF-8
    ];
    tokio::fs::write(&path, png_bytes).await.expect("write png");

    let tool = ScratchpadLoadFileTool {
        store: manager.clone(),
        inherited_names: Vec::new(),
        site: crate::session::ToolSite::for_test()
            .with_cwd(meka_base::workspace::cwd_for_test())
            .with_session_id(session_id_for_test(session_id)),
    };
    let result = tool
        .execute(
            serde_json::json!({"path": path.to_str().unwrap(), "name": "img"}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("execute");

    let text = result.text_content();
    assert!(result.is_error, "got: {text}");
    assert!(text.contains("not valid UTF-8"), "message: {text}");
    assert!(text.contains("image/png"), "message: {text}");
    assert_eq!(
        manager
            .load_scratchpad_entry(session_id, "img")
            .await
            .unwrap(),
        None,
        "binary file must not produce a scratchpad row"
    );
}

#[tokio::test]
async fn scratchpad_load_file_unknown_binary_has_no_mime_line() {
    let manager = Store::for_test().await;
    let session_id = manager
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create");
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("blob.bin");
    // A short run of 0xFF bytes won't match any `infer` signature.
    tokio::fs::write(&path, &[0xFF_u8; 8])
        .await
        .expect("write blob");

    let tool = ScratchpadLoadFileTool {
        store: manager.clone(),
        inherited_names: Vec::new(),
        site: crate::session::ToolSite::for_test()
            .with_cwd(meka_base::workspace::cwd_for_test())
            .with_session_id(session_id_for_test(session_id)),
    };
    let result = tool
        .execute(
            serde_json::json!({"path": path.to_str().unwrap(), "name": "blob"}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("execute");

    let text = result.text_content();
    assert!(result.is_error);
    assert!(text.contains("not valid UTF-8"));
    assert!(
        !text.contains("Detected MIME"),
        "no MIME line expected for unknown binary, message: {text}",
    );
}

#[tokio::test]
async fn scratchpad_save_file_happy_path() {
    let manager = Store::for_test().await;
    let session_id = manager
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create");
    manager
        .save_scratchpad_entry(session_id, "report", "final analysis")
        .await
        .expect("seed");

    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("subdir").join("out.txt");

    let tool = ScratchpadSaveFileTool {
        read_tracker: std::sync::Arc::new(tokio::sync::RwLock::new(
            std::collections::HashMap::new(),
        )),
        scope: meka_base::workspace::WriteScope::unconfined(),
        store: manager,
        parent_session_id: None,
        inherited_names: Vec::new(),
        site: crate::session::ToolSite::for_test()
            .with_cwd(meka_base::workspace::cwd_for_test())
            .with_session_id(session_id_for_test(session_id)),
    };
    let result = tool
        .execute(
            serde_json::json!({"name": "report", "path": path.to_str().unwrap()}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("save");

    assert!(!result.is_error, "got: {}", result.text_content());
    let written = tokio::fs::read_to_string(&path).await.expect("read back");
    assert_eq!(written, "final analysis");
}

#[tokio::test]
async fn scratchpad_save_file_reads_inherited_from_parent() {
    let manager = Store::for_test().await;
    let parent = manager
        .create_session(None, "test-profile".to_string())
        .await
        .expect("parent");
    let child = manager
        .create_child_session_for_test(
            parent,
            None,
            Vec::new(),
            None,
            "read".to_string(),
            "test-profile".to_string(),
        )
        .await
        .expect("child")
        .0;
    manager
        .save_scratchpad_entry(parent, "build_log", "parent-only payload")
        .await
        .expect("seed");

    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("log.txt");

    let tool = ScratchpadSaveFileTool {
        read_tracker: std::sync::Arc::new(tokio::sync::RwLock::new(
            std::collections::HashMap::new(),
        )),
        scope: meka_base::workspace::WriteScope::unconfined(),
        store: manager,
        parent_session_id: Some(parent),
        inherited_names: vec!["build_log".to_string()],
        site: crate::session::ToolSite::for_test()
            .with_cwd(meka_base::workspace::cwd_for_test())
            .with_session_id(session_id_for_test(child)),
    };
    let result = tool
        .execute(
            serde_json::json!({"name": "build_log", "path": path.to_str().unwrap()}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("save");

    assert!(!result.is_error, "got: {}", result.text_content());
    let written = tokio::fs::read_to_string(&path).await.expect("read back");
    assert_eq!(written, "parent-only payload");
}

#[tokio::test]
async fn scratchpad_save_file_missing_entry_errors() {
    let manager = Store::for_test().await;
    let session_id = manager
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create");
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("out.txt");

    let tool = ScratchpadSaveFileTool {
        read_tracker: std::sync::Arc::new(tokio::sync::RwLock::new(
            std::collections::HashMap::new(),
        )),
        scope: meka_base::workspace::WriteScope::unconfined(),
        store: manager,
        parent_session_id: None,
        inherited_names: Vec::new(),
        site: crate::session::ToolSite::for_test()
            .with_cwd(meka_base::workspace::cwd_for_test())
            .with_session_id(session_id_for_test(session_id)),
    };
    let result = tool
        .execute(
            serde_json::json!({"name": "missing", "path": path.to_str().unwrap()}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await;
    assert!(result.is_err(), "missing entry should propagate an error");
}

// -- scratchpad_rename --

#[tokio::test]
async fn scratchpad_rename_happy_path() {
    let manager = Store::for_test().await;
    let session_id = manager
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create");
    manager
        .save_scratchpad_entry(session_id, "draft", "payload")
        .await
        .expect("seed");

    let tool = ScratchpadRenameTool {
        store: manager.clone(),
        inherited_names: Vec::new(),
        site: crate::session::ToolSite::for_test().with_session_id(session_id_for_test(session_id)),
    };
    let result = tool
        .execute(
            serde_json::json!({"old": "draft", "new": "final"}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("rename");

    assert!(!result.is_error, "got: {}", result.text_content());
    assert_eq!(
        manager
            .load_scratchpad_entry(session_id, "draft")
            .await
            .unwrap(),
        None,
        "old name must be gone after rename"
    );
    assert_eq!(
        manager
            .load_scratchpad_entry(session_id, "final")
            .await
            .unwrap(),
        Some("payload".to_string()),
    );
}

#[tokio::test]
async fn scratchpad_rename_source_not_found() {
    let manager = Store::for_test().await;
    let session_id = manager
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create");

    let tool = ScratchpadRenameTool {
        store: manager.clone(),
        inherited_names: Vec::new(),
        site: crate::session::ToolSite::for_test().with_session_id(session_id_for_test(session_id)),
    };
    let result = tool
        .execute(
            serde_json::json!({"old": "absent", "new": "whatever"}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("execute");

    assert!(result.is_error);
    assert!(result.text_content().contains("not found"));
    // No row should appear under the target name.
    assert_eq!(
        manager
            .load_scratchpad_entry(session_id, "whatever")
            .await
            .unwrap(),
        None,
    );
}

#[tokio::test]
async fn scratchpad_rename_target_already_exists() {
    let manager = Store::for_test().await;
    let session_id = manager
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create");
    manager
        .save_scratchpad_entry(session_id, "src", "src-content")
        .await
        .expect("seed src");
    manager
        .save_scratchpad_entry(session_id, "dst", "dst-content")
        .await
        .expect("seed dst");

    let tool = ScratchpadRenameTool {
        store: manager.clone(),
        inherited_names: Vec::new(),
        site: crate::session::ToolSite::for_test().with_session_id(session_id_for_test(session_id)),
    };
    let result = tool
        .execute(
            serde_json::json!({"old": "src", "new": "dst"}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("execute");

    assert!(result.is_error);
    assert!(result.text_content().contains("already exists"));
    // Both rows must be untouched.
    assert_eq!(
        manager
            .load_scratchpad_entry(session_id, "src")
            .await
            .unwrap(),
        Some("src-content".to_string()),
    );
    assert_eq!(
        manager
            .load_scratchpad_entry(session_id, "dst")
            .await
            .unwrap(),
        Some("dst-content".to_string()),
    );
}

#[tokio::test]
async fn scratchpad_rename_blocks_inherited_source() {
    let manager = Store::for_test().await;
    let parent = manager
        .create_session(None, "test-profile".to_string())
        .await
        .expect("parent");
    let child = manager
        .create_child_session_for_test(
            parent,
            None,
            Vec::new(),
            None,
            "read".to_string(),
            "test-profile".to_string(),
        )
        .await
        .expect("child")
        .0;
    manager
        .save_scratchpad_entry(parent, "captured", "parent-data")
        .await
        .expect("seed");

    let tool = ScratchpadRenameTool {
        store: manager.clone(),
        inherited_names: vec!["captured".to_string()],
        site: crate::session::ToolSite::for_test().with_session_id(session_id_for_test(child)),
    };
    let result = tool
        .execute(
            serde_json::json!({"old": "captured", "new": "mine"}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("execute");

    assert!(result.is_error);
    assert!(result.text_content().contains("inherited read-only"));
    // Parent's row stays intact, child has no shadow under either name.
    assert_eq!(
        manager
            .load_scratchpad_entry(parent, "captured")
            .await
            .unwrap(),
        Some("parent-data".to_string()),
    );
    assert_eq!(
        manager.load_scratchpad_entry(child, "mine").await.unwrap(),
        None,
    );
}

#[tokio::test]
async fn scratchpad_rename_blocks_inherited_target() {
    let manager = Store::for_test().await;
    let parent = manager
        .create_session(None, "test-profile".to_string())
        .await
        .expect("parent");
    let child = manager
        .create_child_session_for_test(
            parent,
            None,
            Vec::new(),
            None,
            "read".to_string(),
            "test-profile".to_string(),
        )
        .await
        .expect("child")
        .0;
    manager
        .save_scratchpad_entry(child, "mine", "child-data")
        .await
        .expect("seed");

    let tool = ScratchpadRenameTool {
        store: manager.clone(),
        inherited_names: vec!["captured".to_string()],
        site: crate::session::ToolSite::for_test().with_session_id(session_id_for_test(child)),
    };
    let result = tool
        .execute(
            serde_json::json!({"old": "mine", "new": "captured"}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("execute");

    assert!(result.is_error);
    assert!(result.text_content().contains("inherited read-only"));
    // Child's source row must stay intact, no shadow under inherited name.
    assert_eq!(
        manager.load_scratchpad_entry(child, "mine").await.unwrap(),
        Some("child-data".to_string()),
    );
    assert_eq!(
        manager
            .load_scratchpad_entry(child, "captured")
            .await
            .unwrap(),
        None,
    );
}

// -- scratchpad_merge --

#[tokio::test]
async fn scratchpad_merge_concat_with_headers_default() {
    let manager = Store::for_test().await;
    let session_id = manager
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create");
    for (name, body) in [("a", "first"), ("b", "second"), ("c", "third")] {
        manager
            .save_scratchpad_entry(session_id, name, body)
            .await
            .expect("seed");
    }

    let tool = ScratchpadMergeTool {
        store: manager.clone(),
        parent_session_id: None,
        inherited_names: Vec::new(),
        site: crate::session::ToolSite::for_test().with_session_id(session_id_for_test(session_id)),
    };
    let result = tool
        .execute(
            serde_json::json!({"sources": ["a", "b", "c"], "target": "merged"}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("merge");

    assert!(!result.is_error, "got: {}", result.text_content());
    let stored = manager
        .load_scratchpad_entry(session_id, "merged")
        .await
        .expect("load")
        .expect("present");
    assert!(stored.contains("--- a ---"));
    assert!(stored.contains("--- b ---"));
    assert!(stored.contains("--- c ---"));
    assert!(stored.contains("first"));
    assert!(stored.contains("second"));
    assert!(stored.contains("third"));
}

/// `prefix` adds every own entry that starts with it, in name order, after the named sources,
/// and never the target itself; naming nothing and matching nothing is refused rather than
/// written as an empty entry.
#[tokio::test]
async fn scratchpad_merge_prefix_selects_own_entries_in_name_order() {
    let manager = Store::for_test().await;
    let session_id = manager
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create");
    // Written out of name order, with an unrelated entry and a stale target in the way.
    for (name, body) in [
        ("report-2", "second"),
        ("other", "elsewhere"),
        ("report-1", "first"),
        ("report-all", "stale"),
        ("intro", "preface"),
    ] {
        manager
            .save_scratchpad_entry(session_id, name, body)
            .await
            .expect("seed");
    }
    let tool = ScratchpadMergeTool {
        store: manager.clone(),
        parent_session_id: None,
        inherited_names: Vec::new(),
        site: crate::session::ToolSite::for_test().with_session_id(session_id_for_test(session_id)),
    };

    let result = tool
        .execute(
            serde_json::json!({
                "sources": ["intro"],
                "prefix": "report-",
                "target": "report-all",
                "format": "concat",
            }),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("merge");
    assert!(!result.is_error, "got: {}", result.text_content());
    assert_eq!(
        manager
            .load_scratchpad_entry(session_id, "report-all")
            .await
            .expect("load")
            .expect("present"),
        "preface\nfirst\nsecond",
        "named sources first, then the prefix matches in name order, never the target"
    );
    assert!(
        manager
            .load_scratchpad_entry(session_id, "report-1")
            .await
            .expect("load")
            .is_some(),
        "sources are kept"
    );

    let nothing = tool
        .execute(
            serde_json::json!({"prefix": "missing-", "target": "empty"}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("a refusal is a tool error, not a failure");
    assert!(nothing.is_error);
    assert!(
        manager
            .load_scratchpad_entry(session_id, "empty")
            .await
            .expect("load")
            .is_none(),
        "nothing matched, so nothing is written"
    );
}

#[tokio::test]
async fn scratchpad_merge_json_array_parses_valid_and_quotes_invalid() {
    let manager = Store::for_test().await;
    let session_id = manager
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create");
    manager
        .save_scratchpad_entry(session_id, "obj", r#"{"k":1}"#)
        .await
        .expect("seed obj");
    manager
        .save_scratchpad_entry(session_id, "num", "42")
        .await
        .expect("seed num");
    manager
        .save_scratchpad_entry(session_id, "plain", "not json")
        .await
        .expect("seed plain");

    let tool = ScratchpadMergeTool {
        store: manager.clone(),
        parent_session_id: None,
        inherited_names: Vec::new(),
        site: crate::session::ToolSite::for_test().with_session_id(session_id_for_test(session_id)),
    };
    tool.execute(
        serde_json::json!({
            "sources": ["obj", "num", "plain"],
            "target": "combined",
            "format": "json_array"
        }),
        crate::ToolContext::for_test(CancellationToken::new()),
    )
    .await
    .expect("merge");

    let stored = manager
        .load_scratchpad_entry(session_id, "combined")
        .await
        .expect("load")
        .expect("present");
    let parsed: serde_json::Value = serde_json::from_str(&stored).expect("valid JSON");
    let array = parsed.as_array().expect("array");
    assert_eq!(array.len(), 3);
    assert_eq!(array[0]["k"], serde_json::json!(1));
    assert_eq!(array[1], serde_json::json!(42));
    assert_eq!(array[2], serde_json::json!("not json"));
}

#[tokio::test]
async fn scratchpad_merge_blocks_inherited_target() {
    let manager = Store::for_test().await;
    let parent = manager
        .create_session(None, "test-profile".to_string())
        .await
        .expect("parent");
    let child = manager
        .create_child_session_for_test(
            parent,
            None,
            Vec::new(),
            None,
            "read".to_string(),
            "test-profile".to_string(),
        )
        .await
        .expect("child")
        .0;
    manager
        .save_scratchpad_entry(child, "src", "data")
        .await
        .expect("seed");

    let tool = ScratchpadMergeTool {
        store: manager.clone(),
        parent_session_id: Some(parent),
        inherited_names: vec!["shadow".to_string()],
        site: crate::session::ToolSite::for_test().with_session_id(session_id_for_test(child)),
    };
    let result = tool
        .execute(
            serde_json::json!({"sources": ["src"], "target": "shadow"}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("execute");
    assert!(result.is_error);
    assert!(result.text_content().contains("inherited read-only"));
    assert_eq!(
        manager
            .load_scratchpad_entry(child, "shadow")
            .await
            .unwrap(),
        None,
    );
}

#[tokio::test]
async fn scratchpad_merge_reads_inherited_sources() {
    let manager = Store::for_test().await;
    let parent = manager
        .create_session(None, "test-profile".to_string())
        .await
        .expect("parent");
    let child = manager
        .create_child_session_for_test(
            parent,
            None,
            Vec::new(),
            None,
            "read".to_string(),
            "test-profile".to_string(),
        )
        .await
        .expect("child")
        .0;
    manager
        .save_scratchpad_entry(parent, "shared", "parent payload")
        .await
        .expect("seed parent");
    manager
        .save_scratchpad_entry(child, "mine", "child payload")
        .await
        .expect("seed child");

    let tool = ScratchpadMergeTool {
        store: manager.clone(),
        parent_session_id: Some(parent),
        inherited_names: vec!["shared".to_string()],
        site: crate::session::ToolSite::for_test().with_session_id(session_id_for_test(child)),
    };
    tool.execute(
        serde_json::json!({"sources": ["shared", "mine"], "target": "combined"}),
        crate::ToolContext::for_test(CancellationToken::new()),
    )
    .await
    .expect("merge");

    let stored = manager
        .load_scratchpad_entry(child, "combined")
        .await
        .expect("load")
        .expect("present");
    assert!(stored.contains("parent payload"));
    assert!(stored.contains("child payload"));
}

#[tokio::test]
async fn scratchpad_merge_missing_source_aborts_without_writing() {
    let manager = Store::for_test().await;
    let session_id = manager
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create");
    manager
        .save_scratchpad_entry(session_id, "real", "stuff")
        .await
        .expect("seed");

    let tool = ScratchpadMergeTool {
        store: manager.clone(),
        parent_session_id: None,
        inherited_names: Vec::new(),
        site: crate::session::ToolSite::for_test().with_session_id(session_id_for_test(session_id)),
    };
    let result = tool
        .execute(
            serde_json::json!({"sources": ["real", "missing"], "target": "out"}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await;
    assert!(result.is_err(), "missing source must propagate an error");
    // Target must not have been written.
    assert_eq!(
        manager
            .load_scratchpad_entry(session_id, "out")
            .await
            .unwrap(),
        None,
        "target row must not exist after a failed merge",
    );
}

/// A round's `tool_call` settles as the call it names: the entry named inside its `arguments`
/// takes the output, and a spill is named for the tool that ran, not for `tool_call`. One the
/// door refused for a `scratchpad` beside `arguments` keeps its refusal inline, as the round
/// names it, and saves nothing under either entry it named.
#[tokio::test]
async fn a_tool_call_s_result_settles_as_the_named_tool_s() {
    let store = Store::for_test().await;
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create");
    let large = "x".repeat(MAX_INLINE_RESULT_BYTES + 1);
    let calls = make_assistant_message(vec![
        (
            "call-1",
            "tool_call",
            serde_json::json!({
                "name": "mcp__kv__fetch",
                "arguments": {"key": "a", "scratchpad": "fetched"},
            }),
        ),
        (
            "call-2",
            "tool_call",
            serde_json::json!({
                "name": "mcp__kv__fetch",
                "arguments": {"key": "b", "scratchpad": "inside"},
                "scratchpad": "beside",
            }),
        ),
        (
            "call-3",
            "tool_call",
            serde_json::json!({"name": "mcp__kv__dump", "arguments": {}}),
        ),
    ]);
    let result = |id: &str, text: &str| ContentBlock::ToolResult {
        tool_use_id: id.to_string(),
        content: vec![ToolResultContent::Text {
            text: text.to_string(),
        }],
        is_error: false,
        display: None,
    };
    let refusal = "Tool error: `scratchpad` beside `arguments` is not read.";
    let mut results = vec![
        result("call-1", "value a"),
        result("call-2", refusal),
        result("call-3", &large),
    ];

    let inline = ["call-2".to_string()];
    save_explicit_scratchpad_results(&store, session_id, &[], &inline, &calls, &mut results)
        .await
        .expect("save");
    persist_oversized_results(
        &store,
        session_id,
        &calls,
        &mut results,
        &std::collections::HashMap::new(),
    )
    .await
    .expect("persist");

    let text = |index: usize| match &results[index] {
        ContentBlock::ToolResult { content, .. } => ContentBlock::tool_result_text_content(content),
        other => panic!("a result: {other:?}"),
    };
    assert!(
        text(0).contains("scratchpad entry 'fetched'"),
        "{}",
        text(0)
    );
    assert_eq!(
        store
            .load_scratchpad_entry(session_id, "fetched")
            .await
            .expect("load"),
        Some("value a".to_string())
    );
    assert_eq!(text(1), refusal);
    for entry in ["inside", "beside"] {
        assert_eq!(
            store
                .load_scratchpad_entry(session_id, entry)
                .await
                .expect("load"),
            None,
            "{entry}"
        );
    }
    assert!(
        text(2).contains("name=\"mcp__kv__dump_"),
        "{}",
        &text(2)[..200.min(text(2).len())]
    );
}
