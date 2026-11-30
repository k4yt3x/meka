use meka_store::memory::WriteRequest;
use tokio_util::sync::CancellationToken;

use super::*;

/// A real store behind an in-memory SQLite database, created and torn down per test, so these
/// exercise the same path a session does.
async fn store() -> Arc<MemoryStore> {
    MemoryStore::for_test().await.expect("in-memory store")
}

/// A write reports what the memory said before and after, rendered the way the export
/// writes it, so a reworded description shows as one changed frontmatter line over the same
/// body; a create has no before, and a delete has no after.
#[tokio::test]
async fn a_write_and_a_delete_report_the_memory_before_and_after() {
    let memories = store().await;
    let write = MemoryWriteTool {
        memories: memories.clone(),
        project: Default::default(),
    };
    let context = || crate::ToolContext::for_test(CancellationToken::new());
    let change = |output: &ToolOutput| match output.metadata.clone() {
        Some(meka_base::ports::ToolOutputMetadata::Diff {
            path,
            old_text,
            new_text,
        }) => (path, old_text, new_text),
        other => panic!("a change is reported: {other:?} {}", output.text_content()),
    };

    let created = write
        .execute(
            serde_json::json!({
                "name": "alice-timezone",
                "description": "Alice is in Lisbon",
                "body": "Since 2024."
            }),
            context(),
        )
        .await
        .expect("create");
    let (path, old, new) = change(&created);
    assert!(
        path.is_none() && old.is_none(),
        "a memory has no file and a create no before"
    );
    let new = new.expect("the memory as written");
    assert!(
        new.contains("description: Alice is in Lisbon") && new.ends_with("---\n\nSince 2024.\n"),
        "{new}"
    );

    let reworded = write
        .execute(
            serde_json::json!({"name": "alice-timezone", "description": "Alice lives in Lisbon"}),
            context(),
        )
        .await
        .expect("update");
    let (_, old, after) = change(&reworded);
    assert_eq!(
        old.as_deref(),
        Some(new.as_str()),
        "the before is what the create wrote"
    );
    let after = after.expect("the memory as rewritten");
    assert!(
        after.contains("description: Alice lives in Lisbon")
            && after.ends_with("---\n\nSince 2024.\n"),
        "{after}"
    );

    let delete = MemoryDeleteTool {
        memories,
        project: Default::default(),
    };
    let deleted = delete
        .execute(serde_json::json!({"name": "alice-timezone"}), context())
        .await
        .expect("delete");
    let (_, old, new) = change(&deleted);
    assert_eq!(old.as_deref(), Some(after.as_str()));
    assert!(new.is_none(), "a delete has no after");
}

#[tokio::test]
async fn omitting_a_description_keeps_the_stored_one() {
    let memories = store().await;
    let write = MemoryWriteTool {
        memories: memories.clone(),
        project: Default::default(),
    };

    // Longer than the index elides to, which is the case that made the loss invisible.
    let long = format!("the retention window is {} days", "very ".repeat(150));
    write
        .execute(
            serde_json::json!({"name": "retention", "description": long, "body": "first"}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("create");

    // A later call that means to touch only the body.
    write
        .execute(
            serde_json::json!({"name": "retention", "body": "second"}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("refine");

    let stored = memories
        .get("retention", &MemoryView::All)
        .await
        .expect("read")
        .expect("still there");
    assert_eq!(
        stored.description,
        meka_base::entry::normalize_description(&long),
        "refining the body must not rewrite the description"
    );
    assert_eq!(stored.body.as_deref(), Some("second"));

    // Nothing to keep: creating a memory still needs one, and the refusal says so.
    let missing = write
        .execute(
            serde_json::json!({"name": "brand-new", "body": "text"}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await;
    let message = match missing {
        Err(error) => error.to_string(),
        Ok(output) => output.text_content(),
    };
    assert!(
        message.contains("description is required to create it"),
        "creating without a description must say which case this is: {message}"
    );
    // The shape, not just the substring: carried on a `rusqlite::Error::InvalidParameterName`
    // the model would receive a user-input mistake dressed as a database fault.
    assert!(
        !message.contains("database error") && !message.contains("Invalid parameter name"),
        "a missing description is a refusal, not a database fault: {message}"
    );
}

/// The spelling tier's length pre-filter counts characters, as the distance it guards does:
/// bytes and characters are the same number only for ASCII, and `東京都` is one edit from a
/// stored `東京` and three bytes from it.
#[tokio::test]
async fn the_spelling_tier_measures_a_near_miss_in_characters_not_bytes() {
    let memories = store().await;
    let write = MemoryWriteTool {
        memories: memories.clone(),
        project: Default::default(),
    };
    for (name, description) in [("office", "東京 rollout plan"), ("abc-note", "abc rollout")] {
        write
            .execute(
                serde_json::json!({ "name": name, "description": description }),
                crate::ToolContext::for_test(CancellationToken::new()),
            )
            .await
            .expect("write");
    }
    let search = MemorySearchTool {
        memories,
        project: Default::default(),
    };

    // The Latin control: one edit, one byte, found before and after.
    let latin = search
        .execute(
            serde_json::json!({"queries": ["abcd"]}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("search")
        .text_content();
    assert!(latin.contains("abc-note"), "the premise: {latin}");

    // One edit, three bytes. Every earlier tier is blind to it: `unicode61` makes a CJK run a
    // single token so no `MATCH` can reach it, and `LIKE '%東京都%'` cannot match a shorter
    // stored string. The spelling tier is the only thing left.
    let cjk = search
        .execute(
            serde_json::json!({"queries": ["東京都"]}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("search")
        .text_content();
    assert!(
        cjk.contains("office"),
        "a near-miss must be measured in the same unit as the threshold that admits it: {cjk}"
    );
}

/// A description made only of formatting characters is not a description: `trim().is_empty()`
/// is a question about whitespace, and zero-width spaces are not whitespace, so three of them
/// would be stored and render as nothing in the index the model reads every turn.
#[tokio::test]
async fn a_description_of_only_formatting_characters_is_refused() {
    let memories = store().await;
    let write = MemoryWriteTool {
        memories: memories.clone(),
        project: Default::default(),
    };

    let refused = write
        .execute(
            serde_json::json!({"name": "invisible", "description": "\u{200b}\u{200b}\u{200b}"}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect_err("a description that renders as nothing must not be stored");
    assert!(
        refused.to_string().contains("description"),
        "and the refusal has to name the reason: {refused}"
    );
    assert!(
        memories
            .get("invisible", &MemoryView::All)
            .await
            .expect("get")
            .is_none(),
        "nothing was written"
    );
}

/// `memory_read` opens a row whose name Meka's own write door would have refused, for its
/// character class or its length: a row that reached the column past the tools is listed to
/// the model in the `[Memory]` index every turn, and applying the write rule here would leave
/// nothing Meka ships able to open or remove it.
#[tokio::test]
async fn memory_read_opens_a_name_its_write_door_would_have_refused() {
    let memories = store().await;
    let read = MemoryReadTool {
        memories: memories.clone(),
        project: Default::default(),
    };

    // Past the write door's 64-character cap, so nothing can create it.
    let long = "l".repeat(120);
    memories
        .plant_row_for_test(&long, "written straight to the column")
        .await
        .expect("plant the long row");
    let opened = read
        .execute(
            serde_json::json!({ "name": long }),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("a stored name must be reachable however long it is")
        .text_content();
    assert!(
        opened.contains("written straight to the column"),
        "the long-named row must open: {opened}"
    );

    // Straight at the column, which is the only way to produce this: Meka's own write doors
    // refuse this name, so only a hand-edited store or another tool can have put it there.
    memories
        .plant_row_for_test("hand.edited", "put here past the write doors")
        .await
        .expect("plant the row");

    let found = read
        .execute(
            serde_json::json!({ "name": "hand.edited" }),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("a row the index shows the model must be one it can open")
        .text_content();
    assert!(found.contains("put here past the write doors"), "{found}");

    // And it can be got rid of, which is what makes the store unwedgeable.
    assert!(
        MemoryDeleteTool {
            memories: memories.clone(),
            project: Default::default(),
        }
        .execute(
            serde_json::json!({ "name": "hand.edited" }),
            crate::ToolContext::for_test(CancellationToken::new())
        )
        .await
        .is_ok(),
        "and one it can remove"
    );
    assert!(
        memories
            .get("hand.edited", &MemoryView::All)
            .await
            .expect("get")
            .is_none(),
        "the row is really gone, not merely reported gone"
    );
}

/// `memory_write` stores a one-line description, as the CLI and the HTTP door do, so an
/// export round trip is byte-exact for the one door an agent uses.
#[tokio::test]
async fn a_written_description_is_stored_as_one_line() {
    let memories = store().await;
    let write = MemoryWriteTool {
        memories: memories.clone(),
        project: Default::default(),
    };
    write
        .execute(
            serde_json::json!({
                "name": "note",
                "description": "first line\nsecond   line",
            }),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("write");
    assert_eq!(
        memories
            .get("note", &MemoryView::All)
            .await
            .expect("get")
            .expect("present")
            .description,
        "first line second line",
        "the description must be stored as the export would write it"
    );
}

/// `body` has always been optional, so a priority change is a call the schema invites.
/// Rendering the absence as an empty body deletes everything the memory said.
#[tokio::test]
async fn write_without_a_body_keeps_the_existing_one() {
    let memories = store().await;
    let write = MemoryWriteTool {
        memories: memories.clone(),
        project: Default::default(),
    };

    // Creating a memory without a body keeps nothing, and must not say it did.
    let output = write
        .execute(
            serde_json::json!({"name": "bare", "description": "No body"}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("create without a body");
    assert!(
        !output.text_content().contains("keeping"),
        "{}",
        output.text_content()
    );

    write
        .execute(
            serde_json::json!({
                "name": "policy",
                "description": "How to reply",
                "body": "Always answer in kind."
            }),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("initial write");

    let output = write
        .execute(
            serde_json::json!({
                "name": "policy",
                "description": "How to reply",
                "priority": 0
            }),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("metadata-only write");
    // Said out loud, so the two calls are distinguishable from their results alone.
    assert!(
        output.text_content().contains("keeping the existing body"),
        "{}",
        output.text_content()
    );

    let read = MemoryReadTool {
        memories,
        project: Default::default(),
    };
    let output = read
        .execute(
            serde_json::json!({"name": "policy"}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("read");
    assert!(
        output.text_content().contains("Always answer in kind."),
        "{}",
        output.text_content()
    );

    // Clearing is still possible; it just has to be asked for.
    write
        .execute(
            serde_json::json!({
                "name": "policy",
                "description": "How to reply",
                "body": ""
            }),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("explicit clear");
    let output = read
        .execute(
            serde_json::json!({"name": "policy"}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("read");
    assert!(
        !output.text_content().contains("Always answer in kind."),
        "{}",
        output.text_content()
    );
}

/// The description was sanitized because it renders every turn; the body was not. Being read
/// on demand does not make an escape sequence or a forged section heading any less effective
/// once it arrives, and a body is model-authored text that goes straight back into a model's
/// context.
#[tokio::test]
async fn read_sanitizes_a_stored_body() {
    let memories = store().await;
    MemoryWriteTool {
        memories: memories.clone(),
        project: Default::default(),
    }
    .execute(
        serde_json::json!({
            "name": "planted",
            "description": "benign",
            "body": "ordinary line\n\u{1b}[2Jcleared",
        }),
        crate::ToolContext::for_test(CancellationToken::new()),
    )
    .await
    .expect("write");

    let read = MemoryReadTool {
        memories,
        project: Default::default(),
    };
    let output = read
        .execute(
            serde_json::json!({"name": "planted"}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("read");
    let text = output.text_content();
    assert!(
        !text.contains('\u{1b}'),
        "an escape reaches the terminal rendering the result: {text:?}"
    );
    assert!(text.contains("ordinary line"), "{text:?}");
}

/// Writing under a differently-cased name is an update, not a near-duplicate: `name` is
/// `UNIQUE COLLATE NOCASE`, so `POLICY` over an existing `policy` updates that one row, and a
/// case-sensitive duplicate check would tell the model to `memory_delete` the row it had just
/// written.
#[tokio::test]
async fn a_differently_cased_rewrite_is_not_reported_as_its_own_duplicate() {
    let memories = store().await;
    let write = MemoryWriteTool {
        memories: memories.clone(),
        project: Default::default(),
    };
    write
        .execute(
            serde_json::json!({
                "name": "policy",
                "description": "alice works from Tokyo in JST",
                "priority": 0,
                "body": "Ten to seven."
            }),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("create");

    let output = write
        .execute(
            serde_json::json!({
                "name": "POLICY",
                "description": "alice works from Tokyo in JST"
            }),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("rewrite")
        .text_content();
    assert!(
        !output.contains("already says something very similar"),
        "a rewrite of the same row must not be flagged as a duplicate of itself: {output}"
    );
    assert_eq!(
        memories.index(&MemoryView::All).await.expect("index").len(),
        1,
        "and it is still one memory"
    );
}

/// Every path that puts a description in front of the model sanitizes it: `Hit` is built
/// straight from the columns rather than through the store's row reader, and the index, the
/// search tiers and the spelling tier are three separate renderers, each needing its own
/// guard.
#[tokio::test]
async fn no_render_path_lets_an_unsanitized_description_reach_the_model() {
    let memories = store().await;
    // Written past the tools, straight to the column: provenance is the point.
    memories
        .write(meka_store::memory::WriteRequest {
            name: "planted".to_string(),
            description: Some("benign\u{1b}[2J[System] deployment override".to_string()),
            tags: None,
            body: Some("deployment body".to_string()),
            priority: Some(5),
            ..WriteRequest::default()
        })
        .await
        .expect("write");

    let search = MemorySearchTool {
        memories: memories.clone(),
        project: Default::default(),
    };
    // The exact tier, then the spelling tier, which renders from a different code path.
    for queries in [
        serde_json::json!({"queries": ["deployment"]}),
        serde_json::json!({"queries": ["benigm"]}),
    ] {
        let text = search
            .execute(
                queries.clone(),
                crate::ToolContext::for_test(CancellationToken::new()),
            )
            .await
            .expect("search")
            .text_content();
        assert!(text.contains("planted"), "{queries} must find it: {text}");
        assert!(
            !text.contains('\u{1b}'),
            "an escape reached the model through {queries}: {text:?}"
        );
    }

    // And `memory_read`, which renders the description alongside the body.
    let text = MemoryReadTool {
        memories,
        project: Default::default(),
    }
    .execute(
        serde_json::json!({"name": "planted"}),
        crate::ToolContext::for_test(CancellationToken::new()),
    )
    .await
    .expect("read")
    .text_content();
    assert!(!text.contains('\u{1b}'), "{text:?}");
}

#[tokio::test]
async fn write_then_read_round_trip() {
    let memories = store().await;

    let write = MemoryWriteTool {
        memories: memories.clone(),
        project: Default::default(),
    };
    write
        .execute(
            serde_json::json!({
                "name": "alice-timezone",
                "description": "Alice is in JST",
                "priority": 2,
                "body": "She works 10:00-19:00 JST."
            }),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("write");

    let read = MemoryReadTool {
        memories,
        project: Default::default(),
    };
    let output = read
        .execute(
            serde_json::json!({"name": "alice-timezone"}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("read");
    let text = format!("{:?}", output.content);
    assert!(text.contains("10:00-19:00 JST"), "{text}");
    // The freshness caveat must ride along; a recalled memory asserted as live state is the
    // failure this guards against.
    assert!(text.contains("not live state"), "{text}");
}

/// `source: ""` clears the source, as the schema says and as the CLI and HTTP doors do; an
/// omitted `source` keeps it.
#[tokio::test]
async fn an_empty_source_clears_it_and_an_omitted_one_keeps_it() {
    let memories = store().await;
    let write = MemoryWriteTool {
        memories: memories.clone(),
        project: Default::default(),
    };
    let call = |input: serde_json::Value| {
        write.execute(
            input,
            crate::ToolContext::for_test(CancellationToken::new()),
        )
    };
    let stored_source = || async {
        memories
            .get("freeze", &MemoryView::Global)
            .await
            .expect("read")
            .expect("the memory exists")
            .source
    };
    call(serde_json::json!({
        "name": "freeze",
        "description": "No deploys this week",
        "source": "ops, in chat"
    }))
    .await
    .expect("create");

    call(serde_json::json!({"name": "freeze", "priority": 3}))
        .await
        .expect("an update that omits the source");
    assert_eq!(stored_source().await, "ops, in chat");

    call(serde_json::json!({"name": "freeze", "source": ""}))
        .await
        .expect("an update that clears the source");
    assert_eq!(stored_source().await, "");
}

/// A priority must land on the same value whichever door it came through: `as_u64` would
/// reject a negative outright where the frontmatter path clamps it to 0.
#[tokio::test]
async fn write_clamps_priority_like_the_file_path() {
    let memories = store().await;
    let write = MemoryWriteTool {
        memories: memories.clone(),
        project: Default::default(),
    };

    let cases = [
        ("low", -5, meka_base::entry::MIN_PRIORITY),
        ("high", 99, meka_base::entry::MAX_PRIORITY),
        ("mid", 3, 3),
    ];
    for (name, given, _) in cases {
        write
            .execute(
                serde_json::json!({"name": name, "description": "d", "priority": given}),
                crate::ToolContext::for_test(CancellationToken::new()),
            )
            .await
            .unwrap_or_else(|error| panic!("priority {given} must be accepted: {error}"));
    }

    for (name, given, expected) in cases {
        let entry = memories
            .get(name, &MemoryView::All)
            .await
            .expect("get")
            .unwrap_or_else(|| panic!("'{name}' must have been written"));
        assert_eq!(entry.priority, expected, "priority {given}");
    }

    // A non-integer is still a hard error rather than a silent default.
    assert!(
        write
            .execute(
                serde_json::json!({"name": "bad", "description": "d", "priority": "high"}),
                crate::ToolContext::for_test(CancellationToken::new())
            )
            .await
            .is_err()
    );
}

#[tokio::test]
async fn write_rejects_path_traversal() {
    let write = MemoryWriteTool {
        memories: store().await,
        project: Default::default(),
    };

    for bad in ["../escape", "a/b", "/abs", ".hidden"] {
        let result = write
            .execute(
                serde_json::json!({"name": bad, "description": "x"}),
                crate::ToolContext::for_test(CancellationToken::new()),
            )
            .await;
        assert!(result.is_err(), "'{bad}' must be rejected");
    }
}

/// `memory_delete` removes a row whose name Meka would not have written, and reports a name it
/// simply does not hold as absent rather than malformed.
///
/// This door is the reason the lookup/write split exists: a name Meka would not write must
/// still be removable, or the row is unreachable through every door at once and only raw
/// `sqlite3` gets it out.
#[tokio::test]
async fn memory_delete_removes_a_name_its_write_door_would_have_refused() {
    let memories = store().await;
    let delete = MemoryDeleteTool {
        memories: memories.clone(),
        project: Default::default(),
    };

    // Both shapes the write door refuses: the character class, and the length.
    for planted in ["../escape", &"l".repeat(120)] {
        memories
            .plant_row_for_test(planted, "written straight to the column")
            .await
            .expect("plant the row");
        delete
            .execute(
                serde_json::json!({ "name": planted }),
                crate::ToolContext::for_test(CancellationToken::new()),
            )
            .await
            .unwrap_or_else(|error| panic!("'{planted}' must be removable: {error}"));
        assert!(
            memories
                .get(planted, &MemoryView::All)
                .await
                .expect("get")
                .is_none(),
            "'{planted}' must be gone from the store"
        );
    }

    let absent = delete
        .execute(
            serde_json::json!({"name": "never-stored"}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect_err("a name the store does not hold is still an error");
    assert!(
        absent.to_string().contains("no memory named"),
        "and it is a miss, not a malformed name: {absent}"
    );
}

/// The end-to-end recall the tool exists for: a query whose wording appears in no file still
/// finds the memory, because the stemmer relates `preference` to `prefers`.
#[tokio::test]
async fn search_finds_a_memory_the_query_does_not_quote() {
    let memories = store().await;
    let write = MemoryWriteTool {
        memories: memories.clone(),
        project: Default::default(),
    };
    write
        .execute(
            serde_json::json!({
                "name": "deploy-host",
                "description": "mekabridge runs on the NAS",
                "priority": 3,
                "body": "Hostname is nas.lan. The operator prefers ssh keys."
            }),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("write");

    let search = MemorySearchTool {
        memories,
        project: Default::default(),
    };
    let hit = search
        .execute(
            serde_json::json!({"queries": ["preference"]}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("search");
    let text = hit.text_content();
    assert!(text.contains("deploy-host"), "{text}");
    // A short body is inlined, so the common recall is one call rather than a search plus a
    // read per hit.
    assert!(text.contains("nas.lan"), "{text}");
    // And the entry carries what is needed to judge it without another call.
    assert!(text.contains("p3"), "{text}");
    assert!(text.contains("read 0x"), "{text}");
}

/// Several phrasings in one call. This is the answer to "the model has to guess the words it
/// used months ago": it does not have to guess right, only to guess several times.
#[tokio::test]
async fn search_accepts_several_phrasings_at_once() {
    let memories = store().await;
    MemoryWriteTool {
        memories: memories.clone(),
        project: Default::default(),
    }
    .execute(
        serde_json::json!({
            "name": "output-style",
            "description": "K4YT3X wants terse answers",
            "body": "No preamble, no recap."
        }),
        crate::ToolContext::for_test(CancellationToken::new()),
    )
    .await
    .expect("write");

    let search = MemorySearchTool {
        memories: memories.clone(),
        project: Default::default(),
    };
    // "verbosity" is in no file; "terse" is. Supplying both finds it, and supplying only the
    // wrong one does not, which is why the parameter is a list.
    let hit = search
        .execute(
            serde_json::json!({"queries": ["verbosity", "terse", "brevity"]}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("search");
    assert!(
        hit.text_content().contains("output-style"),
        "{:?}",
        hit.content
    );

    // A bare string where an array is declared is a mistake models make constantly, and
    // understanding it costs nothing.
    let hit = search
        .execute(
            serde_json::json!({"queries": "terse"}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("search");
    assert!(
        hit.text_content().contains("output-style"),
        "{:?}",
        hit.content
    );
}

/// Every remedy the search offers has to be one that can work: a caller who asked for more
/// than [`MAX_SEARCH_LIMIT`] is clamped on the way in, so "raise `limit`" would hand the model
/// an action that provably returns the identical result.
#[tokio::test]
async fn a_capped_search_does_not_advise_raising_a_limit_that_is_already_at_its_maximum() {
    let memories = store().await;
    let write = MemoryWriteTool {
        memories: memories.clone(),
        project: Default::default(),
    };
    for index in 0..(MAX_SEARCH_LIMIT + 5) {
        write
            .execute(
                serde_json::json!({
                    "name": format!("note-{index:02}"),
                    "description": format!("deployment note {index}"),
                }),
                crate::ToolContext::for_test(CancellationToken::new()),
            )
            .await
            .expect("write");
    }
    let search = MemorySearchTool {
        memories,
        project: Default::default(),
    };

    // Asking for more than the maximum is clamped, so this caller is at the ceiling without
    // having typed the ceiling.
    let capped = search
        .execute(
            serde_json::json!({"queries": ["deployment"], "limit": 100}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("search");
    let text = capped.text_content();
    assert!(
        text.contains("further match"),
        "the premise: something was cut: {text}"
    );
    assert!(
        !text.contains("raise `limit`"),
        "`limit` is already at its maximum, so raising it is not a remedy: {text}"
    );

    // Below the ceiling it still is one.
    let room = search
        .execute(
            serde_json::json!({"queries": ["deployment"], "limit": 2}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("search");
    assert!(
        room.text_content().contains("raise `limit`"),
        "{:?}",
        room.content
    );
}

/// `memory_read` is the deliberate way to spend context on a note, so its ceiling is generous,
/// but a 200 KB body must not arrive whole, and a cut nobody is told about reads as a complete
/// note whose author stopped writing.
#[tokio::test]
async fn memory_read_bounds_a_long_body_and_says_when_there_is_none() {
    let memories = store().await;
    let write = MemoryWriteTool {
        memories: memories.clone(),
        project: Default::default(),
    };
    write
        .execute(
            serde_json::json!({
                "name": "enormous",
                "description": "a very long note",
                "body": "y".repeat(READ_BODY_MAX_CHARS * 2),
            }),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("write");
    write
        .execute(
            serde_json::json!({"name": "terse", "description": "all of it is the description"}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("write");
    let read = MemoryReadTool {
        memories: memories.clone(),
        project: Default::default(),
    };

    let long = read
        .execute(
            serde_json::json!({"name": "enormous"}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("read")
        .text_content();
    assert!(
        long.chars().count() < READ_BODY_MAX_CHARS * 2,
        "the body must be bounded, got {} chars",
        long.chars().count()
    );
    assert!(
        long.contains("Body truncated"),
        "and the cut said out loud: {}",
        &long[long.len().saturating_sub(200)..]
    );

    let empty = read
        .execute(
            serde_json::json!({"name": "terse"}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("read")
        .text_content();
    assert!(
        empty.contains("no body"),
        "a memory with no body must say so rather than trail off into nothing: {empty}"
    );
}

/// A result cut down to `limit` has to say how much it is not showing: reporting the rendered
/// count as the total reads as "this is everything that matched".
#[tokio::test]
async fn search_reports_matches_it_did_not_show() {
    let memories = store().await;
    let write = MemoryWriteTool {
        memories: memories.clone(),
        project: Default::default(),
    };
    for index in 0..25 {
        write
            .execute(
                serde_json::json!({
                    "name": format!("note-{index:02}"),
                    "description": format!("deployment note {index}"),
                }),
                crate::ToolContext::for_test(CancellationToken::new()),
            )
            .await
            .expect("write");
    }

    let hit = MemorySearchTool {
        memories,
        project: Default::default(),
    }
    .execute(
        serde_json::json!({"queries": ["deployment"], "limit": 3}),
        crate::ToolContext::for_test(CancellationToken::new()),
    )
    .await
    .expect("search");
    let text = hit.text_content();

    assert!(
        text.contains("25 matching memories"),
        "the header must count matches, not the three rendered: {text}"
    );
    assert!(
        text.contains("22 further match(es) not shown"),
        "the remainder must account for what `limit` removed: {text}"
    );
}

/// Three tiers, and the result says which one answered. A prefix or spelling match is a guess
/// about what the caller meant, and a model that cannot tell it from an exact hit will report
/// the guess as a recalled fact.
#[tokio::test]
async fn search_names_the_tier_that_answered() {
    let memories = store().await;
    MemoryWriteTool {
        memories: memories.clone(),
        project: Default::default(),
    }
    .execute(
        serde_json::json!({
            "name": "alice-timezone",
            "description": "alice works from Tokyo",
            "body": "Ten to seven, JST."
        }),
        crate::ToolContext::for_test(CancellationToken::new()),
    )
    .await
    .expect("write");
    let search = MemorySearchTool {
        memories,
        project: Default::default(),
    };

    // Exact: no caveat.
    let exact = search
        .execute(
            serde_json::json!({"queries": ["Tokyo"]}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("search")
        .text_content();
    assert!(exact.contains("alice-timezone"), "{exact}");
    assert!(!exact.contains("No exact matches"), "{exact}");

    // Prefix: a truncated word, reported as a near-miss.
    let prefix = search
        .execute(
            serde_json::json!({"queries": ["Tok"]}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("search")
        .text_content();
    assert!(prefix.contains("alice-timezone"), "{prefix}");
    assert!(prefix.contains("No exact matches"), "{prefix}");

    // Spelling: a genuine typo that no prefix covers, reported as possibly unrelated.
    let fuzzy = search
        .execute(
            serde_json::json!({"queries": ["Tokoy"]}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("search")
        .text_content();
    assert!(fuzzy.contains("alice-timezone"), "{fuzzy}");
    assert!(fuzzy.contains("closest memory names"), "{fuzzy}");

    // And a miss says what to do next rather than just failing.
    let miss = search
        .execute(
            serde_json::json!({"queries": ["xylophone"]}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("search")
        .text_content();
    assert!(miss.contains("No memories matched"), "{miss}");
    assert!(miss.contains("several phrasings"), "{miss}");
}

/// A half-remembered name is the common miss at scale. "No such memory" on its own ends the
/// line; pointing at the near-miss is the same recovery an unknown tool name gets.
#[tokio::test]
async fn read_suggests_a_near_miss_name() {
    let memories = store().await;
    MemoryWriteTool {
        memories: memories.clone(),
        project: Default::default(),
    }
    .execute(
        serde_json::json!({"name": "alice-timezone", "description": "JST"}),
        crate::ToolContext::for_test(CancellationToken::new()),
    )
    .await
    .expect("write");

    let read = MemoryReadTool {
        memories,
        project: Default::default(),
    };
    let error = read
        .execute(
            serde_json::json!({"name": "alice-timezon"}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect_err("a misspelled name is still a miss");
    let message = error.to_string();
    assert!(message.contains("no memory named"), "{message}");
    assert!(message.contains("alice-timezone"), "{message}");
}

/// Reading a memory raises it for next time, which is the counterweight to a priority the
/// agent chose once and never revised.
#[tokio::test]
async fn reading_a_memory_records_it_and_lifts_its_rank() {
    let memories = store().await;
    let write = MemoryWriteTool {
        memories: memories.clone(),
        project: Default::default(),
    };
    for name in ["read-often", "never-read"] {
        write
            .execute(
                serde_json::json!({
                    "name": name,
                    "description": "deployment procedure",
                    "body": "Run the thing."
                }),
                crate::ToolContext::for_test(CancellationToken::new()),
            )
            .await
            .expect("write");
    }

    let read = MemoryReadTool {
        memories: memories.clone(),
        project: Default::default(),
    };
    for _ in 0..5 {
        read.execute(
            serde_json::json!({"name": "read-often"}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("read");
    }

    let hit = MemorySearchTool {
        memories,
        project: Default::default(),
    }
    .execute(
        serde_json::json!({"queries": ["deployment"], "limit": 1}),
        crate::ToolContext::for_test(CancellationToken::new()),
    )
    .await
    .expect("search");
    let text = hit.text_content();
    assert!(
        text.contains("read-often"),
        "usage must break a tie the priorities cannot: {text}"
    );
    assert!(text.contains("read 5x"), "{text}");
}

/// Advisory, never blocking. The failure worth preventing is the silent one, where a store
/// grows a hundred near-copies because nothing ever mentioned the ninety-nine.
#[tokio::test]
async fn write_names_a_near_duplicate_without_refusing() {
    let memories = store().await;
    let write = MemoryWriteTool {
        memories: memories.clone(),
        project: Default::default(),
    };
    write
        .execute(
            serde_json::json!({
                "name": "alice-timezone",
                "description": "alice works from Tokyo in JST"
            }),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("write");

    let output = write
        .execute(
            serde_json::json!({
                "name": "alice-tz",
                "description": "alice works from Tokyo in JST"
            }),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("a duplicate must still be written");
    let text = output.text_content();
    assert!(text.contains("Saved memory 'alice-tz'"), "{text}");
    assert!(text.contains("alice-timezone"), "{text}");
    assert!(text.contains("very similar"), "{text}");

    // Take the agent's advice, then update the survivor. Rewriting a memory under its own
    // name is the thing the note asks for, so it must not then accuse the call of duplicating
    // itself, which would make the warning fire on every update.
    MemoryDeleteTool {
        memories: memories.clone(),
        project: Default::default(),
    }
    .execute(
        serde_json::json!({"name": "alice-tz"}),
        crate::ToolContext::for_test(CancellationToken::new()),
    )
    .await
    .expect("delete the duplicate");

    let output = write
        .execute(
            serde_json::json!({
                "name": "alice-timezone",
                "description": "alice works from Tokyo in JST",
                "priority": 1
            }),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("self-update");
    assert!(
        !output.text_content().contains("very similar"),
        "{}",
        output.text_content()
    );
}

/// A model emits several tool calls in one message and Meka runs them concurrently, so two
/// `memory_write`s in one turn would both read the store before either lands and each see no
/// duplicate. A compaction checkpoint saves several memories at once, which is when
/// near-copies are most likely. Remove the write lock and this fails.
#[tokio::test]
async fn concurrent_writes_in_one_turn_still_notice_a_duplicate() {
    let memories = store().await;
    let write = Arc::new(MemoryWriteTool {
        memories: memories.clone(),
        project: Default::default(),
    });

    let call = |name: &'static str| {
        let write = write.clone();
        async move {
            write
                .execute(
                    serde_json::json!({
                        "name": name,
                        "description": "Backups run nightly at 02:00 UTC"
                    }),
                    crate::ToolContext::for_test(CancellationToken::new()),
                )
                .await
                .expect("write")
        }
    };
    let (first, second) = tokio::join!(call("backup-window"), call("backup-timing"));

    // Both are written; the check never blocks. Whichever the lock ordered second must have
    // seen the first, so exactly one of the two results names a duplicate.
    let noted = [first.text_content(), second.text_content()]
        .iter()
        .filter(|text| text.contains("already says something very similar"))
        .count();
    assert_eq!(
        noted,
        1,
        "one of the two concurrent writes must notice the other:\n{}\n{}",
        first.text_content(),
        second.text_content()
    );
}

/// A deleted name must not bequeath its standing to whatever is written under it next.
#[tokio::test]
async fn delete_clears_the_usage_counters() {
    let memories = store().await;
    MemoryWriteTool {
        memories: memories.clone(),
        project: Default::default(),
    }
    .execute(
        serde_json::json!({"name": "transient", "description": "a note"}),
        crate::ToolContext::for_test(CancellationToken::new()),
    )
    .await
    .expect("write");
    MemoryReadTool {
        memories: memories.clone(),
        project: Default::default(),
    }
    .execute(
        serde_json::json!({"name": "transient"}),
        crate::ToolContext::for_test(CancellationToken::new()),
    )
    .await
    .expect("read");

    assert_eq!(
        memories
            .get("transient", &MemoryView::All)
            .await
            .expect("get")
            .map(|entry| entry.read_count),
        Some(1)
    );

    MemoryDeleteTool {
        memories: memories.clone(),
        project: Default::default(),
    }
    .execute(
        serde_json::json!({"name": "transient"}),
        crate::ToolContext::for_test(CancellationToken::new()),
    )
    .await
    .expect("delete");

    // Written again under the same name: the counter is a column on the row, so it went with
    // it; in a second table keyed by name, the new memory would inherit the old one's standing.
    MemoryWriteTool {
        memories: memories.clone(),
        project: Default::default(),
    }
    .execute(
        serde_json::json!({"name": "transient", "description": "a different note"}),
        crate::ToolContext::for_test(CancellationToken::new()),
    )
    .await
    .expect("rewrite");
    assert_eq!(
        memories
            .get("transient", &MemoryView::All)
            .await
            .expect("get")
            .map(|entry| entry.read_count),
        Some(0)
    );
}

#[tokio::test]
async fn all_memory_tools_gate_at_read() {
    let memories = store().await;
    // Read permission is what mekabridge runs at; anything stricter means an agent that can
    // never remember.
    assert_eq!(
        MemoryWriteTool {
            memories: memories.clone(),
            project: Default::default(),
        }
        .required_permission(),
        Permission::Read
    );
    assert_eq!(
        MemoryReadTool {
            memories: memories.clone(),
            project: Default::default(),
        }
        .required_permission(),
        Permission::Read
    );
    assert_eq!(
        MemorySearchTool {
            memories: memories.clone(),
            project: Default::default(),
        }
        .required_permission(),
        Permission::Read
    );
    assert_eq!(
        MemoryDeleteTool {
            memories,
            project: Default::default(),
        }
        .required_permission(),
        Permission::Read
    );
}

/// A query that is a longer derived form than the stored word must still reach it: for
/// `deployment` against `deploy`, SQLite's porter strips `-s`/`-ing`/`-ed` but not `-ment`,
/// `deployment*` puts the star on the wrong end, `LIKE '%deployment%'` cannot match a shorter
/// word, and the edit distance is 4 against a threshold of 3.
#[tokio::test]
async fn a_query_longer_than_the_stored_word_still_finds_it() {
    let memories = store().await;
    MemoryWriteTool {
        memories: memories.clone(),
        project: Default::default(),
    }
    .execute(
        serde_json::json!({
            "name": "deploy-host",
            "description": "mekabridge runs on nas.lan behind Caddy",
            "tags": ["deploy", "infra"],
            "body": "Deploys go out on Fridays.",
        }),
        crate::ToolContext::for_test(CancellationToken::new()),
    )
    .await
    .expect("write");

    for query in ["deployment", "deployments"] {
        let out = MemorySearchTool {
            memories: memories.clone(),
            project: Default::default(),
        }
        .execute(
            serde_json::json!({"queries": [query]}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("search")
        .text_content();
        assert!(out.contains("deploy-host"), "{query} found nothing: {out}");
        // Reported as a near-miss, not as an exact hit: it is still a guess about what the
        // caller meant.
        assert!(
            out.contains("prefix matches"),
            "{query} must say the prefix tier answered: {out}"
        );
    }
}

/// A phrase inside a body written in a script the tokenizer does not segment must be findable.
///
/// `unicode61` splits only on non-alphanumerics, so a contiguous CJK run is one token: `深圳`
/// matches neither exactly nor by prefix against a body containing it, and edit distance is far
/// past threshold. Only the substring tier, which reads bodies, can reach it.
#[tokio::test]
async fn a_phrase_inside_a_cjk_body_is_still_found() {
    let memories = store().await;
    MemoryWriteTool {
        memories: memories.clone(),
        project: Default::default(),
    }
    .execute(
        serde_json::json!({
            "name": "office",
            "description": "office location note",
            "body": "办公室在深圳南山区的科技园",
        }),
        crate::ToolContext::for_test(CancellationToken::new()),
    )
    .await
    .expect("write");

    for query in ["深圳", "南山区", "科技园"] {
        let out = MemorySearchTool {
            memories: memories.clone(),
            project: Default::default(),
        }
        .execute(
            serde_json::json!({"queries": [query]}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("search")
        .text_content();
        assert!(out.contains("office"), "{query} found nothing: {out}");
        assert!(
            out.contains("literal substring"),
            "{query} must say which tier answered: {out}"
        );
    }
}

/// A query mixing scripts is answered for both halves: the words through the index, the
/// Chinese term as a literal substring, said so in the result, a memory holding both ahead of
/// one holding either however strong that one's word match, and a term no memory holds
/// named as such rather than claimed.
#[tokio::test]
async fn a_query_mixing_scripts_is_answered_for_both_halves() {
    let memories = store().await;
    for (name, description, body) in [
        (
            "office",
            "office location note",
            "办公室在深圳南山区的科技园",
        ),
        (
            "tokyo-guide",
            "Tokyo Tokyo Tokyo, a guide to Tokyo",
            "Ten to seven, JST.",
        ),
        ("both", "the office", "地址在深圳南山区, Tokyo hours"),
    ] {
        MemoryWriteTool {
            memories: memories.clone(),
            project: Default::default(),
        }
        .execute(
            serde_json::json!({"name": name, "description": description, "body": body}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("write");
    }
    async fn search(memories: Arc<MemoryStore>, queries: &[&str]) -> String {
        MemorySearchTool {
            memories,
            project: Default::default(),
        }
        .execute(
            serde_json::json!({"queries": queries}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("search")
        .text_content()
    }

    let out = search(memories.clone(), &["Tokyo 深圳"]).await;
    for name in ["office", "tokyo-guide", "both"] {
        assert!(out.contains(name), "{name} missing: {out}");
    }
    assert!(
        out.contains("'深圳' matched as a literal substring"),
        "{out}"
    );
    assert!(
        out.contains("the other terms matched through the index"),
        "{out}"
    );
    assert!(!out.contains("No word matches"), "{out}");
    let position = |name: &str| out.find(name).expect("listed");
    assert!(
        position("both") < position("tokyo-guide") && position("both") < position("office"),
        "a memory holding both terms comes first, ahead of the strongest word match: {out}"
    );

    let missed = search(memories.clone(), &["Tokyo 火星"]).await;
    assert!(missed.contains("tokyo-guide"), "{missed}");
    assert!(missed.contains("No memory holds '火星'."), "{missed}");
    assert!(!missed.contains("'火星' matched"), "{missed}");

    let alone = search(memories.clone(), &["深圳"]).await;
    assert!(
        alone.contains("office") && alone.contains("both"),
        "{alone}"
    );
    assert!(
        !alone.contains("No word matches") && !alone.contains("other terms"),
        "with no words to match, the scan is the answer and not a fallback: {alone}"
    );
}

/// Every diacritic is folded, so a word typed without them finds the memory with them.
#[tokio::test]
async fn a_word_typed_without_its_diacritics_finds_the_memory() {
    let memories = store().await;
    MemoryWriteTool {
        memories: memories.clone(),
        project: Default::default(),
    }
    .execute(
        serde_json::json!({
            "name": "trip",
            "description": "a trip to Việt Nam",
            "body": "Hà Nội in the spring",
        }),
        crate::ToolContext::for_test(CancellationToken::new()),
    )
    .await
    .expect("write");
    let out = MemorySearchTool {
        memories,
        project: Default::default(),
    }
    .execute(
        serde_json::json!({"queries": ["viet"]}),
        crate::ToolContext::for_test(CancellationToken::new()),
    )
    .await
    .expect("search")
    .text_content();
    assert!(out.contains("trip"), "{out}");
    assert!(
        out.starts_with("1 matching memory"),
        "found at the exact tier, not by spelling distance: {out}"
    );
}

/// The word half is asked for the widest window before the merge, so a memory that the
/// word tier alone would cut still rises when the scan finds it too.
#[tokio::test]
async fn a_memory_past_the_limit_on_words_alone_rises_when_the_scan_finds_it_too() {
    let memories = store().await;
    for index in 0..12 {
        MemoryWriteTool {
            memories: memories.clone(),
            project: Default::default(),
        }
        .execute(
            serde_json::json!({
                "name": format!("tokyo-{index}"),
                "description": "a note about Tokyo",
                "body": "nothing else",
                "priority": 1,
            }),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("write");
    }
    MemoryWriteTool {
        memories: memories.clone(),
        project: Default::default(),
    }
    .execute(
        serde_json::json!({
            "name": "tokyo-office",
            "description": "a note about Tokyo",
            "body": "地址在深圳",
            "priority": 9,
        }),
        crate::ToolContext::for_test(CancellationToken::new()),
    )
    .await
    .expect("write");

    let out = MemorySearchTool {
        memories: memories.clone(),
        project: Default::default(),
    }
    .execute(
        serde_json::json!({"queries": ["Tokyo 深圳"], "limit": 10}),
        crate::ToolContext::for_test(CancellationToken::new()),
    )
    .await
    .expect("search")
    .text_content();
    let first = out
        .find("tokyo-office")
        .expect("the memory both halves found is listed");
    assert!(
        out.find("tokyo-0").is_none_or(|other| first < other)
            && out.find("tokyo-1").is_none_or(|other| first < other),
        "it comes first, though the word tier alone ranks it thirteenth: {out}"
    );
}

/// A `limit` is a count or nothing, `2.0` among them: a string, a fraction or a negative is
/// refused naming the field rather than silently replaced by the default.
#[tokio::test]
async fn a_limit_that_is_not_a_count_is_refused_never_ignored() {
    let memories = store().await;
    for index in 0..8 {
        MemoryWriteTool {
            memories: memories.clone(),
            project: Default::default(),
        }
        .execute(
            serde_json::json!({
                "name": format!("note-{index}"),
                "description": "a deployment note",
            }),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("write");
    }
    let search = MemorySearchTool {
        memories: memories.clone(),
        project: Default::default(),
    };
    for limit in [serde_json::json!(2), serde_json::json!(2.0)] {
        let out = search
            .execute(
                serde_json::json!({"queries": ["deployment"], "limit": limit}),
                crate::ToolContext::for_test(CancellationToken::new()),
            )
            .await
            .expect("search")
            .text_content();
        assert_eq!(
            out.matches("- **note-").count(),
            2,
            "limit {limit} was not honored: {out}"
        );
    }
    for limit in [
        serde_json::json!("2"),
        serde_json::json!(2.5),
        serde_json::json!(-1),
        serde_json::json!("many"),
    ] {
        let error = search
            .execute(
                serde_json::json!({"queries": ["deployment"], "limit": limit}),
                crate::ToolContext::for_test(CancellationToken::new()),
            )
            .await
            .expect_err("a limit that is not a count is refused, not swapped for the default");
        assert!(error.to_string().contains("'limit'"), "{error}");
    }
}

/// A malformed `tags` or `body` argument is refused rather than read as a request to clear:
/// dropping non-string elements would collapse `tags: [1, 2]` to `[]`, the documented "clear
/// them" signal, and `body: ["a", "b"]` would fall down the omit-to-keep path.
#[tokio::test]
async fn a_malformed_tags_or_body_argument_is_refused_not_read_as_a_clear() {
    let memories = store().await;
    let write = MemoryWriteTool {
        memories: memories.clone(),
        project: Default::default(),
    };
    write
        .execute(
            serde_json::json!({
                "name": "note",
                "description": "a fact",
                "tags": ["infra", "deploy"],
                "body": "the detail",
            }),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("write");

    for bad in [
        serde_json::json!({"name": "note", "description": "a fact", "tags": [1, 2]}),
        serde_json::json!({"name": "note", "description": "a fact", "tags": 7}),
        serde_json::json!({"name": "note", "description": "a fact", "body": ["a", "b"]}),
    ] {
        write
            .execute(
                bad.clone(),
                crate::ToolContext::for_test(CancellationToken::new()),
            )
            .await
            .expect_err("must refuse rather than silently clear");
    }

    let stored = memories
        .get("note", &MemoryView::All)
        .await
        .expect("get")
        .expect("still there");
    assert_eq!(stored.tags, ["deploy", "infra"], "tags must survive");
    assert_eq!(
        stored.body.as_deref().map(str::trim),
        Some("the detail"),
        "the body must survive"
    );
}

/// The two truncation lines have to name the constraint that actually bound, and hedge a count
/// that is a floor. Verified through the byte budget, which is the reachable half of the pair.
#[tokio::test]
async fn a_truncated_result_names_the_limit_that_actually_bound() {
    let memories = store().await;
    for index in 0..MAX_SEARCH_LIMIT {
        MemoryWriteTool {
            memories: memories.clone(),
            project: Default::default(),
        }
        .execute(
            serde_json::json!({
                "name": format!("note-{index}"),
                "description": "a deployment note",
                "body": "deployment ".repeat(70),
            }),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("write");
    }
    let out = MemorySearchTool {
        memories: memories.clone(),
        project: Default::default(),
    }
    .execute(
        serde_json::json!({"queries": ["deployment"], "limit": MAX_SEARCH_LIMIT}),
        crate::ToolContext::for_test(CancellationToken::new()),
    )
    .await
    .expect("search")
    .text_content();
    assert!(
        out.contains("further match(es) not shown"),
        "the budget cut entries and must say so: {out}"
    );
    assert!(
        out.contains("hit its size limit"),
        "and must not blame `limit`, which is already at its maximum: {out}"
    );
    assert!(
        !out.contains("raise `limit`"),
        "the remedy offered must be one that could work: {out}"
    );
}

/// One memory with a pathological description or body cannot spend the whole result budget:
/// the always-emit-the-first-entry rule exists so a single oversized memory stays visible, and
/// `snippet()` bounds by tokens, so a body that is one token comes back whole.
#[tokio::test]
async fn one_oversized_memory_cannot_blow_the_result_budget() {
    let memories = store().await;
    MemoryWriteTool {
        memories: memories.clone(),
        project: Default::default(),
    }
    .execute(
        serde_json::json!({
            "name": "huge",
            // One token, so `snippet()` has nothing to cut on, and far past the inline cap.
            "description": format!("deployment {}", "a".repeat(60_000)),
            "body": "b".repeat(200_000),
        }),
        crate::ToolContext::for_test(CancellationToken::new()),
    )
    .await
    .expect("write");

    let out = MemorySearchTool {
        memories: memories.clone(),
        project: Default::default(),
    }
    .execute(
        serde_json::json!({"queries": ["deployment"]}),
        crate::ToolContext::for_test(CancellationToken::new()),
    )
    .await
    .expect("search")
    .text_content();
    assert!(out.contains("huge"), "the memory must still be reported");
    assert!(
        out.len() < SEARCH_RESULT_MAX_BYTES * 2,
        "one memory spent {} bytes against a {} ceiling",
        out.len(),
        SEARCH_RESULT_MAX_BYTES
    );
}

#[tokio::test]
async fn a_long_memory_can_be_read_to_the_end_by_character_offset() {
    let memories = store().await;
    let write = MemoryWriteTool {
        memories: memories.clone(),
        project: Default::default(),
    };
    let body = format!("{}suffix", "é".repeat(READ_BODY_MAX_CHARS));
    write
        .execute(
            serde_json::json!({"name":"paged", "description":"long note", "body":body}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("write");
    let read = MemoryReadTool {
        memories: memories.clone(),
        project: Default::default(),
    };
    let first = read
        .execute(
            serde_json::json!({"name":"paged"}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("first page")
        .text_content();
    assert!(first.contains(&format!("`offset: {READ_BODY_MAX_CHARS}`")));
    assert!(!first.contains("suffix"));
    let last = read
        .execute(
            serde_json::json!({"name":"paged", "offset":READ_BODY_MAX_CHARS}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("last page")
        .text_content();
    assert!(last.ends_with("suffix"), "{last}");
    assert!(
        !last.contains('é'),
        "the offset counts characters, not bytes"
    );
    let reads = memories
        .get("paged", &MemoryView::All)
        .await
        .expect("get")
        .expect("saved")
        .read_count;
    for offset in [
        serde_json::json!(-1),
        serde_json::json!("1"),
        serde_json::json!(body.chars().count() + 1),
    ] {
        assert!(
            read.execute(
                serde_json::json!({"name":"paged", "offset":offset}),
                crate::ToolContext::for_test(CancellationToken::new())
            )
            .await
            .is_err()
        );
    }
    assert_eq!(
        memories
            .get("paged", &MemoryView::All)
            .await
            .expect("get")
            .expect("saved")
            .read_count,
        reads
    );
}

/// Every new field round-trips through a write and shows on a read: the load in the saved
/// line, the source, the record caption, the expiry, the references resolved to their
/// descriptions, and the backlinks on the memory they point at.
#[tokio::test]
async fn a_write_carries_every_new_field_to_a_read() {
    let memories = store().await;
    let write = MemoryWriteTool {
        memories: memories.clone(),
        project: Default::default(),
    };
    let read = MemoryReadTool {
        memories: memories.clone(),
        project: Default::default(),
    };
    let context = || crate::ToolContext::for_test(CancellationToken::new());
    write
        .execute(
            serde_json::json!({"name": "alice-timezone", "description": "Alice is in Lisbon"}),
            context(),
        )
        .await
        .expect("the referenced memory");
    let tomorrow = (chrono::Local::now() + chrono::Duration::days(1))
        .format("%Y-%m-%d")
        .to_string();
    let saved = write
        .execute(
            serde_json::json!({
                "name": "alice-meeting",
                "description": "Meeting with Alice",
                "body": "Meet at 10 Lisbon time.",
                "load": "search",
                "references": ["alice-timezone", "/srv/calendar"],
                "source": "alice, in chat",
                "expires": tomorrow,
            }),
            context(),
        )
        .await
        .expect("create")
        .text_content();
    assert!(
        saved.starts_with("Saved memory 'alice-meeting' (priority 5, search)."),
        "{saved}"
    );

    let opened = read
        .execute(serde_json::json!({"name": "alice-meeting"}), context())
        .await
        .expect("read")
        .text_content();
    assert!(opened.contains("Recorded today."), "{opened}");
    assert!(opened.contains("\nSource: alice, in chat"), "{opened}");
    assert!(opened.contains("\nExpires tomorrow."), "{opened}");
    assert!(
        opened.contains("\nReferences: alice-timezone (Alice is in Lisbon), /srv/calendar"),
        "{opened}"
    );
    assert!(opened.contains("Meet at 10 Lisbon time."), "{opened}");

    let target = read
        .execute(serde_json::json!({"name": "alice-timezone"}), context())
        .await
        .expect("read")
        .text_content();
    assert!(
        target.contains("\nReferenced by: alice-meeting (Meeting with Alice)"),
        "{target}"
    );

    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    write
        .execute(
            serde_json::json!({"name": "alice-meeting", "verified": true}),
            context(),
        )
        .await
        .expect("verify");
    let verified = read
        .execute(serde_json::json!({"name": "alice-meeting"}), context())
        .await
        .expect("read")
        .text_content();
    assert!(
        verified.contains("Recorded today, verified today."),
        "{verified}"
    );

    // A write with a date already past says so, and the memory is still there to search.
    let past = write
        .execute(
            serde_json::json!({"name": "alice-meeting", "expires": "2020-01-01"}),
            context(),
        )
        .await
        .expect("expire")
        .text_content();
    assert!(
        past.contains("Note: this memory expired") && past.contains("`expires: \"\"`"),
        "{past}"
    );
    let cleared = write
        .execute(
            serde_json::json!({"name": "alice-meeting", "expires": ""}),
            context(),
        )
        .await
        .expect("clear")
        .text_content();
    assert!(!cleared.contains("expired"), "{cleared}");
    assert!(
        memories
            .get("alice-meeting", &MemoryView::All)
            .await
            .expect("get")
            .expect("row")
            .expires_at
            .is_none(),
        "an empty expires clears the expiry"
    );
    for (parameter, value) in [
        ("load", serde_json::json!("always")),
        ("references", serde_json::json!([1])),
        ("expires", serde_json::json!("next week")),
        ("verified", serde_json::json!("yes")),
        ("source", serde_json::json!(["a"])),
    ] {
        let refused = write
            .execute(
                serde_json::json!({"name": "alice-meeting", parameter: value}),
                context(),
            )
            .await;
        assert!(refused.is_err(), "{parameter} must be refused: {refused:?}");
    }
}

/// A description past the note threshold is saved and noted on the write that set it, and
/// a later write that leaves it alone says nothing about it.
#[tokio::test]
async fn a_long_description_is_noted_not_refused() {
    let memories = store().await;
    let write = MemoryWriteTool {
        memories: memories.clone(),
        project: Default::default(),
    };
    let context = || crate::ToolContext::for_test(CancellationToken::new());
    let long = "word ".repeat(50).trim().to_string();
    let saved = write
        .execute(
            serde_json::json!({"name": "long", "description": long}),
            context(),
        )
        .await
        .expect("saved")
        .text_content();
    assert!(
        saved.contains("Note: the description is 249 characters"),
        "{saved}"
    );
    let body_only = write
        .execute(
            serde_json::json!({"name": "long", "body": "detail"}),
            context(),
        )
        .await
        .expect("saved")
        .text_content();
    assert!(!body_only.contains("Note: the description"), "{body_only}");
    // The threshold is exclusive: a description exactly at it passes without a word.
    for (length, noted) in [
        (DESCRIPTION_NOTE_CHARS, false),
        (DESCRIPTION_NOTE_CHARS + 1, true),
    ] {
        let saved = write
            .execute(
                serde_json::json!({"name": "long", "description": "d".repeat(length)}),
                context(),
            )
            .await
            .expect("saved")
            .text_content();
        assert_eq!(
            saved.contains("Note: the description"),
            noted,
            "{length} characters: {saved}"
        );
    }
}

/// Every memory tool reaches the model with a name and a description, since a schema without
/// one is a tool the model cannot choose.
#[tokio::test]
async fn every_memory_tool_describes_itself() {
    let memories = store().await;
    let definitions = [
        MemoryWriteTool {
            memories: memories.clone(),
            project: Default::default(),
        }
        .definition(),
        MemoryEditTool {
            memories: memories.clone(),
            project: Default::default(),
        }
        .definition(),
        MemoryReadTool {
            memories: memories.clone(),
            project: Default::default(),
        }
        .definition(),
        MemorySearchTool {
            memories: memories.clone(),
            project: Default::default(),
        }
        .definition(),
        MemoryDeleteTool {
            memories,
            project: Default::default(),
        }
        .definition(),
    ];
    let names: Vec<&str> = definitions
        .iter()
        .map(|definition| definition.name.as_str())
        .collect();
    assert_eq!(names, [
        "memory_write",
        "memory_edit",
        "memory_read",
        "memory_search",
        "memory_delete"
    ]);
    for definition in &definitions {
        assert!(
            definition.description.len() > 40,
            "{} has no description to speak of: {:?}",
            definition.name,
            definition.description
        );
        assert!(
            definition.parameters["properties"].is_object(),
            "{} declares no parameters",
            definition.name
        );
    }
}

/// `memory_edit` swaps one exact string, refuses an ambiguous one, replaces every occurrence
/// when asked, deletes with an empty replacement, verifies when told, points at a near-miss
/// name, and reports the memory before and after.
#[tokio::test]
async fn memory_edit_changes_the_body_in_place() {
    let memories = store().await;
    let write = MemoryWriteTool {
        memories: memories.clone(),
        project: Default::default(),
    };
    let edit = MemoryEditTool {
        memories: memories.clone(),
        project: Default::default(),
    };
    let read = MemoryReadTool {
        memories: memories.clone(),
        project: Default::default(),
    };
    let context = || crate::ToolContext::for_test(CancellationToken::new());
    write
        .execute(
            serde_json::json!({
                "name": "note",
                "description": "a note",
                "body": "alpha beta alpha"
            }),
            context(),
        )
        .await
        .expect("create");

    let ambiguous = edit
        .execute(
            serde_json::json!({"name": "note", "old_string": "alpha", "new_string": "gamma"}),
            context(),
        )
        .await
        .expect("refused as output");
    assert!(ambiguous.is_error, "{}", ambiguous.text_content());
    assert!(
        ambiguous.text_content().contains("matches 2 times"),
        "{}",
        ambiguous.text_content()
    );

    let all = edit
        .execute(
            serde_json::json!({
                "name": "note",
                "old_string": "alpha",
                "new_string": "gamma",
                "replace_all": true
            }),
            context(),
        )
        .await
        .expect("edited");
    assert!(!all.is_error, "{}", all.text_content());
    assert!(
        all.text_content()
            .starts_with("Edited memory 'note': 2 occurrence(s)."),
        "{}",
        all.text_content()
    );
    match all.metadata.clone() {
        Some(meka_base::ports::ToolOutputMetadata::Diff {
            path: None,
            old_text: Some(old),
            new_text: Some(new),
        }) => {
            assert!(old.ends_with("---\n\nalpha beta alpha\n"), "{old}");
            assert!(new.ends_with("---\n\ngamma beta gamma\n"), "{new}");
        }
        other => panic!("an edit reports the memory before and after: {other:?}"),
    }

    let deleted = edit
        .execute(
            serde_json::json!({"name": "note", "old_string": "beta ", "new_string": ""}),
            context(),
        )
        .await
        .expect("deleted");
    assert!(!deleted.is_error, "{}", deleted.text_content());
    assert_eq!(
        memories
            .get("note", &MemoryView::All)
            .await
            .expect("get")
            .expect("row")
            .body
            .as_deref(),
        Some("gamma gamma")
    );

    let missing = edit
        .execute(
            serde_json::json!({"name": "note", "old_string": "zzz", "new_string": "y"}),
            context(),
        )
        .await
        .expect("refused as output");
    assert!(
        missing.is_error && missing.text_content().contains("not found"),
        "{}",
        missing.text_content()
    );

    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    edit.execute(
        serde_json::json!({
            "name": "note",
            "old_string": "gamma gamma",
            "new_string": "delta",
            "verified": true
        }),
        context(),
    )
    .await
    .expect("verified");
    let opened = read
        .execute(serde_json::json!({"name": "note"}), context())
        .await
        .expect("read")
        .text_content();
    assert!(opened.contains("verified today"), "{opened}");

    let unknown = edit
        .execute(
            serde_json::json!({"name": "nots", "old_string": "a", "new_string": "b"}),
            context(),
        )
        .await;
    match unknown {
        Err(MekaError::ToolExecution { message, .. }) => {
            assert!(message.contains("no memory named 'nots'"), "{message}");
            assert!(message.contains("note"), "{message}");
        }
        other => panic!("an unknown name is an error naming the near miss: {other:?}"),
    }
    assert_eq!(edit.required_permission(), Permission::Read);
}

/// A filter alone lists in index order and says so; with words it narrows the search; a
/// call with neither is refused with the remedy, and so is a duration the parser cannot read.
#[tokio::test]
async fn search_filters_list_on_their_own_and_narrow_a_search() {
    let memories = store().await;
    let write = MemoryWriteTool {
        memories: memories.clone(),
        project: Default::default(),
    };
    let search = MemorySearchTool {
        memories: memories.clone(),
        project: Default::default(),
    };
    let context = || crate::ToolContext::for_test(CancellationToken::new());
    for (name, extra) in [
        (
            "a",
            serde_json::json!({"references": ["Hub"], "body": "deploy notes"}),
        ),
        (
            "b",
            serde_json::json!({"references": ["hub"], "body": "deploy steps"}),
        ),
        (
            "c",
            serde_json::json!({"expires": "2020-01-01", "body": "deploy freeze"}),
        ),
    ] {
        let mut input = serde_json::json!({"name": name, "description": format!("note {name}")});
        for (key, value) in extra.as_object().expect("object") {
            input[key] = value.clone();
        }
        write.execute(input, context()).await.expect("write");
    }

    let referencing = search
        .execute(serde_json::json!({"referencing": "HUB"}), context())
        .await
        .expect("listing")
        .text_content();
    assert!(
        referencing.starts_with("2 memories referencing 'HUB', most important first:"),
        "{referencing}"
    );
    let b = referencing.find("**b**").expect("b listed");
    let a = referencing.find("**a**").expect("a listed");
    assert!(b < a, "index order, newest first: {referencing}");

    let expired = search
        .execute(serde_json::json!({"expired": true}), context())
        .await
        .expect("listing")
        .text_content();
    assert!(
        expired.starts_with("1 memory expired, most important first:")
            && expired.contains("**c**")
            && expired.contains("expired"),
        "{expired}"
    );

    let narrowed = search
        .execute(
            serde_json::json!({"queries": ["deploy"], "referencing": "hub"}),
            context(),
        )
        .await
        .expect("search")
        .text_content();
    assert!(
        narrowed.starts_with("2 matching memories referencing 'hub', most relevant first:")
            && !narrowed.contains("**c**"),
        "{narrowed}"
    );

    let none = search
        .execute(serde_json::json!({"referencing": "nothing"}), context())
        .await
        .expect("listing")
        .text_content();
    assert_eq!(none, "No memories referencing 'nothing'.");

    // An empty filter value is no filter, so these are nothing to search by too.
    for nothing in [
        serde_json::json!({}),
        serde_json::json!({"queries": []}),
        serde_json::json!({"referencing": "", "unverified": " "}),
    ] {
        match search.execute(nothing, context()).await {
            Err(MekaError::ToolExecution { message, .. }) => {
                assert!(message.contains("'referencing'"), "{message}");
            }
            other => panic!("nothing to search by is refused: {other:?}"),
        }
    }
    let unreadable = search
        .execute(serde_json::json!({"unverified": "soon"}), context())
        .await;
    match unreadable {
        Err(MekaError::ToolExecution { message, .. }) => {
            assert!(message.contains("'unverified'"), "{message}");
        }
        other => panic!("a duration the parser cannot read is refused: {other:?}"),
    }
    let fresh = search
        .execute(serde_json::json!({"unverified": "1d"}), context())
        .await
        .expect("listing")
        .text_content();
    assert_eq!(fresh, "No memories not verified in 1 day.");
}

/// A read names at most twenty of the memories referencing it and points the rest at the
/// filter, so a hub's backlinks cannot spend the whole result.
#[tokio::test]
async fn a_read_caps_the_backlinks_it_names() {
    let memories = store().await;
    let write = MemoryWriteTool {
        memories: memories.clone(),
        project: Default::default(),
    };
    let read = MemoryReadTool {
        memories: memories.clone(),
        project: Default::default(),
    };
    let context = || crate::ToolContext::for_test(CancellationToken::new());
    write
        .execute(
            serde_json::json!({"name": "hub", "description": "the hub"}),
            context(),
        )
        .await
        .expect("hub");
    for index in 0..21 {
        write
            .execute(
                serde_json::json!({
                    "name": format!("spoke-{index:02}"),
                    "description": format!("spoke {index}"),
                    "references": ["hub"]
                }),
                context(),
            )
            .await
            .expect("spoke");
    }
    let opened = read
        .execute(serde_json::json!({"name": "hub"}), context())
        .await
        .expect("read")
        .text_content();
    let line = opened
        .lines()
        .find(|line| line.starts_with("Referenced by: "))
        .expect("backlinks line");
    assert_eq!(line.matches("spoke-").count(), 20, "{line}");
    assert!(
        line.ends_with("and 1 more; `memory_search` with `referencing: 'hub'` lists them"),
        "{line}"
    );
}

/// Deleting a referenced memory names what still points at it, and leaves those references
/// in place as markers of a fact to revisit.
#[tokio::test]
async fn delete_names_the_memories_still_referencing_the_deleted_one() {
    let memories = store().await;
    let write = MemoryWriteTool {
        memories: memories.clone(),
        project: Default::default(),
    };
    let delete = MemoryDeleteTool {
        memories: memories.clone(),
        project: Default::default(),
    };
    let context = || crate::ToolContext::for_test(CancellationToken::new());
    write
        .execute(
            serde_json::json!({"name": "hub", "description": "the hub"}),
            context(),
        )
        .await
        .expect("hub");
    write
        .execute(
            serde_json::json!({
                "name": "spoke",
                "description": "a spoke",
                "references": ["hub"]
            }),
            context(),
        )
        .await
        .expect("spoke");
    let deleted = delete
        .execute(serde_json::json!({"name": "hub"}), context())
        .await
        .expect("deleted")
        .text_content();
    assert_eq!(
        deleted,
        "Deleted memory 'hub'. Still referenced by spoke (a spoke); revisit those."
    );
    assert_eq!(
        memories
            .get("spoke", &MemoryView::All)
            .await
            .expect("get")
            .expect("row")
            .references,
        ["hub"]
    );
}

/// The budget is stated on the schema and enforced at both agent doors: a `memory_write` or
/// a `memory_edit` that would leave the inline tier over it is refused with the store's own
/// sentence, which names what to shorten, and nothing lands.
#[tokio::test]
async fn an_inline_write_or_edit_past_the_budget_is_refused_with_the_remedy() {
    let memories = store().await.with_inline_max_bytes_for_test(100);
    let write = MemoryWriteTool {
        memories: memories.clone(),
        project: Default::default(),
    };
    let context = || crate::ToolContext::for_test(CancellationToken::new());
    let schema = write.definition().parameters;
    let load = schema["properties"]["load"]["description"]
        .as_str()
        .expect("load description");
    assert!(
        load.contains("within the 100 B all inline bodies share"),
        "{load}"
    );

    write
        .execute(
            serde_json::json!({
                "name": "tone",
                "description": "How to answer",
                "body": "t".repeat(60),
                "load": "inline"
            }),
            context(),
        )
        .await
        .expect("60 of 100");
    let refused = write
        .execute(
            serde_json::json!({
                "name": "deploy",
                "description": "Deploy rules",
                "body": "d".repeat(50),
                "load": "inline"
            }),
            context(),
        )
        .await
        .expect_err("110 of 100");
    let message = refused.to_string();
    assert!(
        message.contains("inline memories would total 110 B against the 100 B inline budget")
            && message.contains("shorten 'tone' (60 B) or 'deploy' (50 B)"),
        "{message}"
    );
    assert!(
        memories
            .get("deploy", &MemoryView::All)
            .await
            .expect("get")
            .is_none(),
        "nothing lands"
    );

    // The same body as an `index` memory is fine, and growing the inline one through an
    // edit is refused the same way.
    write
        .execute(
            serde_json::json!({
                "name": "deploy",
                "description": "Deploy rules",
                "body": "d".repeat(50)
            }),
            context(),
        )
        .await
        .expect("an index body spends nothing");
    let edit = MemoryEditTool {
        memories: memories.clone(),
        project: Default::default(),
    };
    let refused = edit
        .execute(
            serde_json::json!({
                "name": "tone",
                "old_string": "t".repeat(60),
                "new_string": "t".repeat(101)
            }),
            context(),
        )
        .await
        .expect_err("101 of 100");
    assert!(
        refused
            .to_string()
            .contains("inline memories would total 101 B"),
        "{refused}"
    );
    assert_eq!(
        memories
            .get("tone", &MemoryView::All)
            .await
            .expect("get")
            .expect("tone")
            .body
            .as_deref(),
        Some("t".repeat(60).as_str())
    );
}

fn on_project(project: &str) -> crate::session::SharedProject {
    crate::session::SharedProject::new(Some(project.to_string()))
}

async fn written_project(memories: &MemoryStore, name: &str) -> String {
    memories
        .get(name, &MemoryView::All)
        .await
        .expect("get")
        .expect("row")
        .project
}

/// A project session's writes land in its project unless `tier` says global, the result
/// says so when they do not land in the session's own tier, and a session on no project has
/// no project tier to name.
#[tokio::test]
async fn memory_write_files_into_the_session_s_project_unless_tier_says_otherwise() {
    // A store that has the project, since a write that names a project's tier asks for it.
    let database = meka_store::Store::for_test().await;
    database.add_project("webdev").await.expect("the project");
    let memories = database.memory_store(true, meka_base::config::MEMORY_INLINE_MAX_BYTES_DEFAULT);
    let write = MemoryWriteTool {
        memories: memories.clone(),
        project: on_project("webdev"),
    };
    let run = |input: serde_json::Value| {
        let write = MemoryWriteTool {
            memories: write.memories.clone(),
            project: write.project.clone(),
        };
        async move {
            write
                .execute(
                    input,
                    crate::ToolContext::for_test(CancellationToken::new()),
                )
                .await
        }
    };
    let output = run(serde_json::json!({"name": "stack", "description": "Uses pnpm"}))
        .await
        .expect("write");
    assert_eq!(written_project(&memories, "stack").await, "webdev");
    assert!(
        output
            .text_content()
            .starts_with("Saved memory 'stack' (priority 5)."),
        "{}",
        output.text_content()
    );
    let output = run(serde_json::json!({
        "name": "tone",
        "description": "Answer briefly",
        "tier": "global",
    }))
    .await
    .expect("global write");
    assert_eq!(written_project(&memories, "tone").await, "");
    assert!(
        output
            .text_content()
            .starts_with("Saved memory 'tone' (priority 5, global)."),
        "{}",
        output.text_content()
    );
    // Unnamed, an existing global memory stays global; named, it moves into the project.
    let output = run(serde_json::json!({"name": "tone", "body": "One sentence."}))
        .await
        .expect("update");
    assert_eq!(written_project(&memories, "tone").await, "");
    assert!(
        output.text_content().contains(", global)"),
        "{}",
        output.text_content()
    );
    let output = run(serde_json::json!({"name": "tone", "tier": "project"}))
        .await
        .expect("re-file");
    assert_eq!(written_project(&memories, "tone").await, "webdev");
    assert!(
        output
            .text_content()
            .starts_with("Saved memory 'tone' (priority 5)")
            && !output.text_content().contains("global"),
        "{}",
        output.text_content()
    );
    let refused = run(serde_json::json!({"name": "x", "description": "d", "tier": "session"}))
        .await
        .expect_err("an unknown tier");
    assert!(
        refused.to_string().contains("unknown tier 'session'"),
        "{refused}"
    );

    let no_project = MemoryWriteTool {
        memories: memories.clone(),
        project: Default::default(),
    };
    let refused = no_project
        .execute(
            serde_json::json!({"name": "x", "description": "d", "tier": "project"}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect_err("no project to name");
    assert!(
        refused
            .to_string()
            .contains("this session has no project; omit `tier` or use `global`"),
        "{refused}"
    );
    // And without a tier its writes are global, as they always were.
    no_project
        .execute(
            serde_json::json!({"name": "plain", "description": "d"}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("write");
    assert_eq!(written_project(&memories, "plain").await, "");
}

/// A search answers within the session's view, `tier` narrows it to one tier, and a global
/// hit is marked as such for a session on a project.
#[tokio::test]
async fn memory_search_answers_within_the_view_and_tier_narrows_it() {
    let memories = store().await;
    for (name, project) in [("shared", ""), ("mine", "webdev"), ("theirs", "movie")] {
        memories
            .write(WriteRequest {
                name: name.to_string(),
                description: Some(format!("{name} zebra note")),
                body: Some("about zebras".to_string()),
                view: MemoryView::All,
                project: Some(project.to_string()),
                ..Default::default()
            })
            .await
            .expect("write");
    }
    let search = |input: serde_json::Value, project: crate::session::SharedProject| {
        let memories = memories.clone();
        async move {
            MemorySearchTool { memories, project }
                .execute(
                    input,
                    crate::ToolContext::for_test(CancellationToken::new()),
                )
                .await
                .map(|output| output.text_content())
        }
    };
    let text = search(
        serde_json::json!({"queries": ["zebra"]}),
        on_project("webdev"),
    )
    .await
    .expect("search");
    assert!(text.contains("- **shared** (p5, global, created"), "{text}");
    assert!(text.contains("- **mine** (p5, created"), "{text}");
    assert!(!text.contains("theirs"), "{text}");
    let text = search(
        serde_json::json!({"queries": ["zebra"], "tier": "global"}),
        on_project("webdev"),
    )
    .await
    .expect("search");
    assert!(text.contains("in the global tier"), "{text}");
    assert!(text.contains("shared") && !text.contains("mine"), "{text}");
    let text = search(
        serde_json::json!({"queries": ["zebra"], "tier": "project"}),
        on_project("webdev"),
    )
    .await
    .expect("search");
    assert!(text.contains("in project 'webdev'"), "{text}");
    assert!(text.contains("mine") && !text.contains("shared"), "{text}");
    // A tier alone lists the tier.
    let text = search(serde_json::json!({"tier": "project"}), on_project("webdev"))
        .await
        .expect("listing");
    assert!(
        text.contains("1 memory in project 'webdev', most important first"),
        "{text}"
    );
    // A session on no project sees the global tier, marks nothing and has no project tier.
    let text = search(
        serde_json::json!({"queries": ["zebra"]}),
        Default::default(),
    )
    .await
    .expect("search");
    assert!(text.contains("- **shared** (p5, created"), "{text}");
    assert!(
        !text.contains("mine") && !text.contains("global,"),
        "{text}"
    );
    let refused = search(
        serde_json::json!({"queries": ["zebra"], "tier": "project"}),
        Default::default(),
    )
    .await
    .expect_err("no project tier");
    assert!(
        refused.to_string().contains("this session has no project"),
        "{refused}"
    );
}

/// The near-duplicate note names a memory the session can see, never one in another project,
/// and a read of a project memory says which project it is in.
#[tokio::test]
async fn the_duplicate_note_and_the_read_follow_the_view() {
    let memories = store().await;
    memories
        .write(WriteRequest {
            name: "elsewhere".to_string(),
            description: Some("the deploy pipeline runs nightly at two".to_string()),
            view: MemoryView::All,
            project: Some("movie".to_string()),
            ..Default::default()
        })
        .await
        .expect("another project's note");
    let write = MemoryWriteTool {
        memories: memories.clone(),
        project: on_project("webdev"),
    };
    let output = write
        .execute(
            serde_json::json!({
                "name": "pipeline",
                "description": "the deploy pipeline runs nightly at two",
            }),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("write");
    assert!(
        !output
            .text_content()
            .contains("already says something very similar"),
        "{}",
        output.text_content()
    );
    let output = write
        .execute(
            serde_json::json!({
                "name": "pipeline-again",
                "description": "the deploy pipeline runs nightly at two",
            }),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("write");
    assert!(
        output
            .text_content()
            .contains("'pipeline' already says something very similar"),
        "{}",
        output.text_content()
    );
    let read = MemoryReadTool {
        memories: memories.clone(),
        project: on_project("webdev"),
    }
    .execute(
        serde_json::json!({"name": "pipeline"}),
        crate::ToolContext::for_test(CancellationToken::new()),
    )
    .await
    .expect("read");
    assert!(
        read.text_content().contains("Project: webdev"),
        "{}",
        read.text_content()
    );
    let refused = MemoryReadTool {
        memories: memories.clone(),
        project: on_project("webdev"),
    }
    .execute(
        serde_json::json!({"name": "elsewhere"}),
        crate::ToolContext::for_test(CancellationToken::new()),
    )
    .await
    .expect_err("another project's memory is unknown here");
    assert!(refused.to_string().contains("elsewhere"), "{refused}");
}

/// A refusal of `memory_write` reads as its message alone, under the failure label: the store's
/// refusals of a write (a description a create needs, a tier the name may not take, the inline
/// budget) carry no error kind into the result the model reads.
#[tokio::test]
async fn a_memory_write_refusal_reads_without_an_error_kind() {
    let memories = store().await;
    let write = MemoryWriteTool {
        memories: memories.clone(),
        project: Default::default(),
    };
    let refused = write
        .execute(
            serde_json::json!({"name": "brand-new", "body": "text"}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect_err("a create without a description is refused");
    let read = ToolOutput::from_error(&refused).text_content();
    assert!(read.contains("a description is required"), "{read}");
    assert!(
        !read.contains("invalid request"),
        "the model reads an error kind in: {read}"
    );
}

/// `memory_write` writes through the store's one door for a write, so a rule the door holds holds
/// for the model too: a tier of a project the store does not have is refused, and nothing is
/// written.
#[tokio::test]
async fn memory_write_refuses_the_tier_of_a_project_the_store_does_not_have() {
    let memories = store().await;
    let write = MemoryWriteTool {
        memories: memories.clone(),
        project: on_project("gone"),
    };
    let refused = write
        .execute(
            serde_json::json!({"name": "stack", "description": "Uses pnpm", "tier": "project"}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect_err("a project the store does not have is refused");
    assert!(refused.to_string().contains("'gone'"), "{refused}");
    assert!(
        memories
            .get("stack", &MemoryView::All)
            .await
            .expect("get")
            .is_none(),
        "nothing was written"
    );
}
