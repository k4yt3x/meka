use std::sync::Arc;

use meka_base::conversation::{CompactionRecord, Conversation, Role};
use meka_store::Store;
use tokio_util::sync::CancellationToken;

use super::*;

/// Minimal fake tool for testing the registry-lookup paths of `LoadToolTool` without dragging
/// in `ToolRegistry::build_default`.
struct FakeTool {
    name: String,
    description: String,
    schema: serde_json::Value,
}

#[async_trait]
impl Tool for FakeTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: self.name.clone(),
            description: self.description.clone(),
            parameters: self.schema.clone(),
            ..Default::default()
        }
    }

    fn required_permission(&self) -> Permission {
        Permission::Read
    }

    async fn execute(
        &self,
        _input: serde_json::Value,
        _context: crate::tools::ToolContext,
    ) -> Result<crate::tools::ToolOutput> {
        Ok(crate::tools::ToolOutput::text(String::new(), false))
    }
}

type ToolStorage = Arc<RwLock<crate::tools::Registered>>;
type DeferredStorage = Arc<RwLock<HashSet<String>>>;

/// Test fixture: holds the strong `Arc`s for `tools` and `deferred` so the `Weak`s inside
/// `LoadToolTool` stay live for the duration of a test. `take()` either field to simulate
/// registry teardown.
struct Fixture {
    tools: Option<ToolStorage>,
    deferred: Option<DeferredStorage>,
    tool_load: LoadToolTool,
    tool_search: ToolSearchTool,
}

fn fake_tool(name: &str) -> Arc<dyn Tool> {
    Arc::new(FakeTool {
        name: name.to_string(),
        description: format!("Fixture tool {name}."),
        schema: serde_json::json!({
            "type": "object",
            "properties": {"url": {"type": "string", "description": "Page URL"}},
            "required": ["url"]
        }),
    }) as Arc<dyn Tool>
}

fn build_test_tool(registered: Vec<Arc<dyn Tool>>, deferred_names: &[&str]) -> Fixture {
    build_test_tool_at(
        registered,
        deferred_names,
        crate::tools::tests::shared_permission_for_test(),
    )
}

/// The fixture under a session at `permission`, for the callability lines.
fn build_test_tool_at(
    registered: Vec<Arc<dyn Tool>>,
    deferred_names: &[&str],
    permission: SharedPermission,
) -> Fixture {
    let mut list = crate::tools::Registered::default();
    for tool in registered {
        list.insert(tool);
    }
    let tools: ToolStorage = Arc::new(RwLock::new(list));
    let deferred: DeferredStorage = Arc::new(RwLock::new(
        deferred_names.iter().map(|n| n.to_string()).collect(),
    ));
    let overrides = Arc::new(HashMap::new());
    let tool_load = LoadToolTool {
        tools: Arc::downgrade(&tools),
        deferred: Arc::downgrade(&deferred),
        // No manager attached: these fixtures exercise the plain registry paths, so an
        // unfindable name must still produce the generic "not registered" message.
        mcp_manager: std::sync::Weak::new(),
        permission_overrides: Arc::clone(&overrides),
        permission: permission.clone(),
        profile: Arc::new(std::sync::OnceLock::new()),
    };
    let tool_search = ToolSearchTool {
        loader: tool_load.clone(),
    };
    Fixture {
        tools: Some(tools),
        deferred: Some(deferred),
        tool_load,
        tool_search,
    }
}

fn described_tool(name: &str, description: &str) -> Arc<dyn Tool> {
    Arc::new(FakeTool {
        name: name.to_string(),
        description: description.to_string(),
        schema: serde_json::json!({"type": "object", "properties": {}}),
    }) as Arc<dyn Tool>
}

/// A tool that requires `required`, for the callability lines.
struct RestrictedTool {
    name: String,
    required: Permission,
}

#[async_trait]
impl Tool for RestrictedTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: self.name.clone(),
            description: "Fixture requiring a level.".to_string(),
            parameters: serde_json::json!({"type": "object", "properties": {}}),
            ..Default::default()
        }
    }

    fn required_permission(&self) -> Permission {
        self.required
    }

    async fn execute(
        &self,
        _input: serde_json::Value,
        _context: crate::tools::ToolContext,
    ) -> Result<crate::tools::ToolOutput> {
        Ok(crate::tools::ToolOutput::text(String::new(), false))
    }
}

fn ida_tools() -> Vec<Arc<dyn Tool>> {
    vec![
        described_tool("mcp__ida__xrefs_to", "Cross-references to an address."),
        described_tool("mcp__ida__xrefs_from", "Cross-references from an address."),
        described_tool(
            "mcp__ida__decompile",
            "Decompile a function; the pseudocode lists xrefs too.",
        ),
    ]
}

async fn search(fixture: &Fixture, query: &str) -> ToolOutput {
    fixture
        .tool_search
        .execute(
            serde_json::json!({"query": query}),
            crate::tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("a search answers")
}

/// The line under `name`'s entry: what a call would do, and whether the tool is deferred.
fn status_of(text: &str, name: &str) -> String {
    let start = text
        .find(&format!("- **{name}**"))
        .unwrap_or_else(|| panic!("{name} in {text}"));
    text[start..]
        .lines()
        .nth(1)
        .expect("a status line")
        .trim()
        .to_string()
}

fn read_level() -> SharedPermission {
    SharedPermission::new(
        Permission::Read,
        meka_base::permission::EnabledPermissions::ALL,
    )
}

/// Put the fixture's tools on a wire with `delivery`; both tools share the one cell.
fn deliver(fixture: &Fixture, delivery: meka_provider::DeferredToolDelivery) {
    let published = meka_provider::PublishedProfile::detached(&meka_provider::ResolvedProfile {
        provider: Arc::new(
            meka_provider::mock::MockProvider::from_rounds(Vec::new()).delivering(delivery),
        ),
        profile: "test".to_string(),
        context_window: 1_000,
        vision: true,
        max_output_tokens: None,
    });
    let _already_set = fixture.tool_load.profile.set(published);
}

/// Put the fixture's tools on a wire that rejects `name`; both tools share the one cell.
fn reject(fixture: &Fixture, name: &str) {
    let published = meka_provider::PublishedProfile::detached(&meka_provider::ResolvedProfile {
        provider: Arc::new(
            meka_provider::mock::MockProvider::from_rounds(Vec::new()).rejecting(name),
        ),
        profile: "test".to_string(),
        context_window: 1_000,
        vision: true,
        max_output_tokens: None,
    });
    let _already_set = fixture.tool_load.profile.set(published);
}

/// A name the wire rejects is not loadable and not searchable, while the rest of a batch
/// still loads: the refusal is a sentence per name, not a failed call.
#[tokio::test]
async fn a_name_the_wire_rejects_is_neither_loaded_nor_found() {
    let fixture = build_test_tool(vec![fake_tool("mcp_probe"), fake_tool("fixture_alpha")], &[
        "mcp_probe",
        "fixture_alpha",
    ]);
    reject(&fixture, "mcp_probe");
    let alone = fixture
        .tool_load
        .execute(
            serde_json::json!({"name": "mcp_probe"}),
            crate::tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("answers");
    assert!(alone.is_error);
    let text = meka_base::conversation::ContentBlock::tool_result_text_content(&alone.content);
    assert_eq!(text, not_carried_refusal("mcp_probe"));

    let batch = fixture
        .tool_load
        .execute(
            serde_json::json!({"name": ["mcp_probe", "fixture_alpha"]}),
            crate::tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("answers");
    assert!(!batch.is_error, "the other name still loads");
    let text = meka_base::conversation::ContentBlock::tool_result_text_content(&batch.content);
    assert!(text.contains(&not_carried_refusal("mcp_probe")), "{text}");
    assert!(text.contains("# fixture_alpha"), "{text}");

    let found = search(&fixture, "probe").await;
    assert!(found.is_error, "nothing the wire carries matches");
    let found = search(&fixture, "fixture").await;
    let text = meka_base::conversation::ContentBlock::tool_result_text_content(&found.content);
    assert!(
        text.contains("fixture_alpha") && !text.contains("mcp_probe"),
        "{text}"
    );
}

/// A name that resolves to nothing is answered with the matches the wire carries, never with
/// a tool the wire rejects.
#[tokio::test]
async fn a_load_miss_suggests_only_what_the_wire_carries() {
    let fixture = build_test_tool(vec![fake_tool("mcp_probe"), fake_tool("fixture_alpha")], &[
        "mcp_probe",
        "fixture_alpha",
    ]);
    reject(&fixture, "mcp_probe");
    let missed = fixture
        .tool_load
        .execute(
            serde_json::json!({"name": "probe"}),
            crate::tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("answers");
    let text = meka_base::conversation::ContentBlock::tool_result_text_content(&missed.content);
    assert!(text.contains("is not registered"), "{text}");
    assert!(!text.contains("mcp_probe"), "{text}");
}

fn references_in(output: &ToolOutput) -> Vec<String> {
    output
        .content
        .iter()
        .filter_map(|item| match item {
            ToolResultContent::ToolReference { tool_name } => Some(tool_name.clone()),
            _ => None,
        })
        .collect()
}

/// On a wire that declares its deferred tools, a load names the tool for the wire to expand
/// and carries no schema text of its own; on a wire that appends, the schema is the text.
#[tokio::test]
async fn a_load_on_a_declaring_wire_answers_with_a_reference_and_no_schema() {
    let appending = build_test_tool(vec![fake_tool("fixture_alpha")], &["fixture_alpha"]);
    let output = appending
        .tool_load
        .execute(
            serde_json::json!({"name": "fixture_alpha"}),
            crate::tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("loads");
    let text = meka_base::conversation::ContentBlock::tool_result_text_content(&output.content);
    assert!(text.contains("## Schema"), "{text}");
    assert!(references_in(&output).is_empty());

    let declaring = build_test_tool(vec![fake_tool("fixture_alpha")], &["fixture_alpha"]);
    deliver(&declaring, meka_provider::DeferredToolDelivery::Referenced);
    let output = declaring
        .tool_load
        .execute(
            serde_json::json!({"name": "fixture_alpha"}),
            crate::tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("loads");
    assert!(
        !output
            .content
            .iter()
            .any(|item| matches!(item, ToolResultContent::Text { .. })),
        "a reference rides alone: {:?}",
        output.content
    );
    assert!(!output.is_error);
    assert_eq!(references_in(&output), vec!["fixture_alpha"]);
}

/// A load the references cannot answer whole, because a name resolved to nothing or the batch
/// passed the cap, loads nothing and says so as an error, so the scan records no name from it;
/// text cannot ride beside a reference, and a partial load with no word about the rest would
/// leave the model believing it holds a schema it never saw.
#[tokio::test]
async fn a_load_a_reference_cannot_answer_whole_loads_nothing_on_a_declaring_wire() {
    let fixture = build_test_tool(vec![fake_tool("fixture_alpha")], &["fixture_alpha"]);
    deliver(&fixture, meka_provider::DeferredToolDelivery::Referenced);
    let output = fixture
        .tool_load
        .execute(
            serde_json::json!({"name": ["fixture_alpha", "fixture_missing"]}),
            crate::tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("answers");
    assert!(output.is_error);
    assert!(references_in(&output).is_empty());
    let text = meka_base::conversation::ContentBlock::tool_result_text_content(&output.content);
    assert!(text.contains("fixture_missing"), "{text}");
    assert!(
        text.contains("Nothing was loaded") && text.contains("Call `tool_load` again"),
        "{text}"
    );

    let over_the_cap: Vec<String> = (0..=crate::tools::MAX_LOAD_TOOL_BATCH)
        .map(|index| format!("fixture_{index}"))
        .collect();
    let many = build_test_tool(
        over_the_cap.iter().map(|name| fake_tool(name)).collect(),
        &over_the_cap.iter().map(String::as_str).collect::<Vec<_>>(),
    );
    deliver(&many, meka_provider::DeferredToolDelivery::Searched);
    let output = many
        .tool_search
        .execute(
            serde_json::json!({"names": over_the_cap}),
            crate::tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("answers");
    assert!(output.is_error);
    assert!(references_in(&output).is_empty());
    let text = meka_base::conversation::ContentBlock::tool_result_text_content(&output.content);
    assert!(
        text.contains("at most") && text.contains("Call `tool_search` again"),
        "the remedy names the door this wire loads through: {text}"
    );
}

/// A search on a declaring wire loads what it shows, as references; `names` on a search is a
/// load, which is how the Responses wire's one search item does both jobs.
#[tokio::test]
async fn a_search_on_a_declaring_wire_loads_its_matches_and_names_load_outright() {
    let fixture = build_test_tool(
        vec![fake_tool("fixture_alpha"), fake_tool("fixture_beta")],
        &["fixture_alpha"],
    );
    let before = search(&fixture, "fixture").await;
    assert!(
        references_in(&before).is_empty(),
        "appending wires reference nothing"
    );
    let function = fixture.tool_search.definition().parameters;
    assert!(
        function["properties"].get("names").is_none()
            && function["required"] == serde_json::json!(["query"]),
        "Meka's own function takes a query and nothing else: {function}"
    );
    let by_names = serde_json::json!({"names": ["fixture_alpha"]});
    assert!(
        fixture
            .tool_search
            .execute(
                by_names.clone(),
                crate::tools::ToolContext::for_test(CancellationToken::new()),
            )
            .await
            .is_err(),
        "names load nothing where the function is Meka's: the query is required"
    );

    deliver(&fixture, meka_provider::DeferredToolDelivery::Searched);
    let item = fixture.tool_search.definition().parameters;
    assert!(
        item["properties"].get("names").is_some() && item.get("required").is_none(),
        "the endpoint's item takes names beside the query: {item}"
    );
    let found = search(&fixture, "fixture").await;
    assert_eq!(
        references_in(&found),
        vec!["fixture_alpha"],
        "only the deferred match is a reference; the active one needs none"
    );
    assert!(
        !found
            .content
            .iter()
            .any(|item| matches!(item, ToolResultContent::Text { .. })),
        "the references stand alone: {:?}",
        found.content
    );
    let named = fixture
        .tool_search
        .execute(
            by_names,
            crate::tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("loads by name");
    assert_eq!(references_in(&named), vec!["fixture_alpha"]);
    let empty = fixture
        .tool_search
        .execute(
            serde_json::json!({"names": []}),
            crate::tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect_err("an empty list is no load, so the query is required");
    assert!(empty.to_string().contains("query"), "{empty}");
    assert!(
        !named
            .content
            .iter()
            .any(|item| matches!(item, ToolResultContent::Text { .. })),
        "{:?}",
        named.content
    );
}

#[tokio::test]
async fn a_query_ranks_name_matches_above_description_matches() {
    let fixture = build_test_tool(ida_tools(), &[]);
    let text = search(&fixture, "xrefs").await.text_content();
    let position = |name: &str| {
        text.find(name)
            .unwrap_or_else(|| panic!("{name} in {text}"))
    };
    // Both `xrefs_*` tools carry the word in their name; `decompile` only in its description.
    assert!(
        position("mcp__ida__xrefs_from") < position("mcp__ida__decompile"),
        "{text}"
    );
    assert!(
        position("mcp__ida__xrefs_to") < position("mcp__ida__decompile"),
        "{text}"
    );
}

#[tokio::test]
async fn a_bare_segment_ranks_its_namespaced_tool_first() {
    let fixture = build_test_tool(ida_tools(), &[]);
    let text = search(&fixture, "xrefs_to").await.text_content();
    let first = text
        .lines()
        .find(|line| line.starts_with("- **"))
        .expect("a match");
    assert!(first.starts_with("- **mcp__ida__xrefs_to**"), "{text}");
}

/// Fourteen longer names share every word of `get_item`, and the alphabet puts most of them
/// first; the tool asked for by name, or by the name its server gave it, leads regardless and
/// is never cut by the result limit.
#[tokio::test]
async fn the_tool_asked_for_by_name_leads_the_results() {
    let qualifiers = [
        "account", "address", "basket", "catalog", "contact", "delivery", "event", "file",
        "invoice", "ledger", "note", "order", "payment", "receipt",
    ];
    let mut tools: Vec<Arc<dyn Tool>> = qualifiers
        .iter()
        .map(|qualifier| described_tool(&format!("mcp__records__get_{qualifier}_item"), "Get one."))
        .collect();
    tools.push(described_tool("mcp__records__get_item", "Get one."));
    // Shorter than the tool asked for and made of the same words, so a tiebreak on length
    // would put it first; only the exact final segment ranks the right one above it.
    tools.push(described_tool("mcp__a__item_get", "Get one."));
    let fixture = build_test_tool(tools, &[]);
    for query in ["get_item", "mcp__records__get_item", "  Get_Item "] {
        let text = search(&fixture, query).await.text_content();
        let first = text
            .lines()
            .find(|line| line.starts_with("- **"))
            .expect("a match");
        assert!(
            first.starts_with("- **mcp__records__get_item**"),
            "{query}: {text}"
        );
    }
}

#[tokio::test]
async fn a_misspelled_term_still_finds_the_tool() {
    let fixture = build_test_tool(ida_tools(), &[]);
    let text = search(&fixture, "xerfs").await.text_content();
    assert!(text.contains("mcp__ida__xrefs_to"), "{text}");
}

#[tokio::test]
async fn a_query_that_matches_nothing_says_so() {
    let fixture = build_test_tool(ida_tools(), &[]);
    let output = search(&fixture, "kubernetes").await;
    assert!(output.is_error);
    assert_eq!(output.text_content(), "No tool matches 'kubernetes'.");
}

/// A blank query and an absent one are the same mistake, refused the way every string
/// parameter is refused.
#[tokio::test]
async fn an_empty_query_is_refused() {
    let fixture = build_test_tool(ida_tools(), &[]);
    for input in [serde_json::json!({"query": "   "}), serde_json::json!({})] {
        let outcome = fixture
            .tool_search
            .execute(
                input,
                crate::tools::ToolContext::for_test(CancellationToken::new()),
            )
            .await;
        assert!(outcome.is_err());
    }
}

#[tokio::test]
async fn results_are_capped_and_the_rest_are_counted() {
    let tools: Vec<Arc<dyn Tool>> = (0..14)
        .map(|index| described_tool(&format!("mcp__s__thing_{index:02}"), "A thing."))
        .collect();
    let fixture = build_test_tool(tools, &[]);
    let text = search(&fixture, "thing").await.text_content();
    let shown = text.lines().filter(|line| line.starts_with("- **")).count();
    assert_eq!(shown, TOOL_SEARCH_MAX_RESULTS, "{text}");
    assert!(text.contains("4 more match; narrow the query."), "{text}");
}

#[tokio::test]
async fn a_result_says_whether_a_tool_is_callable_now_or_needs_loading() {
    let fixture = build_test_tool(ida_tools(), &["mcp__ida__xrefs_to"]);
    let text = search(&fixture, "xrefs").await.text_content();
    assert!(
        status_of(&text, "mcp__ida__xrefs_to").contains("deferred: use `tool_load`"),
        "{text}"
    );
    assert!(
        !status_of(&text, "mcp__ida__xrefs_from").contains("deferred"),
        "{text}"
    );
}

/// The status comes from the door dispatch uses, read against the live level and switch, so
/// the same registry answers differently after the user toggles approvals.
#[tokio::test]
async fn a_result_says_whether_a_call_would_run_ask_or_be_refused() {
    let tools: Vec<Arc<dyn Tool>> = vec![
        described_tool("thing_read", "Read a thing."),
        Arc::new(RestrictedTool {
            name: "thing_write".to_string(),
            required: Permission::Unrestricted,
        }),
    ];
    let permission = read_level();
    let fixture = build_test_tool_at(tools, &[], permission.clone());
    let text = search(&fixture, "thing").await.text_content();
    assert_eq!(
        status_of(&text, "thing_read"),
        "is allowed at your level",
        "{text}"
    );
    assert_eq!(
        status_of(&text, "thing_write"),
        "is above your level (requires `unrestricted`, you are at `read`); a call is refused",
        "{text}"
    );
    permission.set_approvals(true);
    let text = search(&fixture, "thing").await.text_content();
    assert_eq!(
        status_of(&text, "thing_write"),
        "is above your level (requires `unrestricted`, you are at `read`); a call would need \
             the user's approval",
        "{text}"
    );
}

#[tokio::test]
async fn tool_load_states_callability_under_each_schema() {
    let fixture = build_test_tool_at(
        vec![Arc::new(RestrictedTool {
            name: "mcp__x__wipe".to_string(),
            required: Permission::Unrestricted,
        })],
        &["mcp__x__wipe"],
        read_level(),
    );
    let output = fixture
        .tool_load
        .execute(
            serde_json::json!({"name": "mcp__x__wipe"}),
            crate::tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("a load answers");
    assert!(!output.is_error);
    let text = output.text_content();
    assert!(
        text.contains(
            "This tool is above your level (requires `unrestricted`, you are at `read`); a \
                 call is refused."
        ),
        "{text}"
    );
    assert!(text.contains("## Schema"), "{text}");
}

/// A load of a tool that is already active answers "call it directly", and that advice has to
/// carry the same level check a deferred load does, or a model at `read` is sent into a
/// refusal `tool_search` would have named.
#[tokio::test]
async fn an_active_tool_s_load_still_states_its_callability() {
    let tools: Vec<Arc<dyn Tool>> = vec![
        described_tool("thing_read", "Read a thing."),
        Arc::new(RestrictedTool {
            name: "thing_write".to_string(),
            required: Permission::Unrestricted,
        }),
    ];
    let fixture = build_test_tool_at(tools, &[], read_level());
    let output = fixture
        .tool_load
        .execute(
            serde_json::json!({"name": ["thing_read", "thing_write"]}),
            crate::tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("a load answers");
    let text = output.text_content();
    assert!(
        text.contains(
            "Tool 'thing_read' is already in the API catalog and is allowed at your level."
        ),
        "{text}"
    );
    assert!(
        text.contains(
            "Tool 'thing_write' is already in the API catalog and is above your level (requires \
                 `unrestricted`, you are at `read`); a call is refused."
        ),
        "{text}"
    );
    let refused = text
        .split("Tool 'thing_write'")
        .nth(1)
        .expect("refused tool section");
    assert!(!refused.contains("Call it directly"), "{refused}");
}

/// A bare word is not a near miss of any namespaced name, so the edit-distance hint has
/// nothing; the keyword matches are what turn the miss into a next step.
#[tokio::test]
async fn tool_load_s_miss_offers_keyword_matches() {
    let fixture = build_test_tool(ida_tools(), &["mcp__ida__xrefs_to"]);
    let output = fixture
        .tool_load
        .execute(
            serde_json::json!({"name": "xrefs"}),
            crate::tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("a load answers");
    assert!(output.is_error);
    let text = output.text_content();
    assert!(text.contains("not registered"), "{text}");
    assert!(text.contains("Tools matching 'xrefs':"), "{text}");
    assert!(text.contains("mcp__ida__xrefs_to"), "{text}");
}

#[tokio::test]
async fn load_tool_unknown_name() {
    let fixture = build_test_tool(Vec::new(), &[]);
    let tool_load = &fixture.tool_load;
    let result = tool_load
        .execute(
            serde_json::json!({"name": "nonexistent"}),
            crate::tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("should return Ok");
    assert!(result.is_error);
    let text = result.text_content();
    assert!(text.contains("not registered"));
    assert!(text.contains("[Tool discovery]"));
    // And it must not also claim the schema arrived.
    assert!(
        !text.contains("next model request within this turn"),
        "a load that resolved nothing must not promise a schema: {text}"
    );
}

#[tokio::test]
async fn load_tool_missing_name_field() {
    let fixture = build_test_tool(Vec::new(), &[]);
    let tool_load = &fixture.tool_load;
    let result = tool_load
        .execute(
            serde_json::json!({}),
            crate::tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await;
    assert!(result.is_err());
}

#[tokio::test]
async fn load_tool_returns_schema_for_deferred_tool() {
    let fake = Arc::new(FakeTool {
        name: "mcp__notion__fetch".to_string(),
        description: "Fetch a Notion page by URL or ID.".to_string(),
        schema: serde_json::json!({
            "type": "object",
            "properties": {
                "url": {"type": "string", "description": "Page URL"}
            },
            "required": ["url"]
        }),
    }) as Arc<dyn Tool>;
    let fixture = build_test_tool(vec![fake], &["mcp__notion__fetch"]);
    let tool_load = &fixture.tool_load;

    let result = tool_load
        .execute(
            serde_json::json!({"name": "mcp__notion__fetch"}),
            crate::tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("should return Ok");

    assert!(!result.is_error, "deferred-tool load should succeed");
    let text = result.text_content();
    assert!(text.contains("mcp__notion__fetch"));
    assert!(text.contains("Fetch a Notion page"));
    assert!(text.contains("## Schema"));
    // The schema body must be the actual tool's schema, not a placeholder.
    assert!(text.contains("\"url\""));
    assert!(text.contains("\"required\""));
    assert!(text.contains("next model request within this turn"));
}

#[tokio::test]
async fn load_tool_already_available_tool() {
    // Registered but not in the deferred set: a success, so the scanner records a name that
    // was already in the active set.
    let fake = Arc::new(FakeTool {
        name: "file_read".to_string(),
        description: "Read a file from disk.".to_string(),
        schema: serde_json::json!({"type": "object"}),
    }) as Arc<dyn Tool>;
    let fixture = build_test_tool(vec![fake], &[]);
    let tool_load = &fixture.tool_load;

    let result = tool_load
        .execute(
            serde_json::json!({"name": "file_read"}),
            crate::tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("should return Ok");

    assert!(!result.is_error);
    let text = result.text_content();
    assert!(text.contains("already in the API catalog"));
    assert!(text.contains("file_read"));
    // Must NOT render the schema block; the model already has it.
    assert!(!text.contains("## Schema"));
}

#[tokio::test]
async fn load_tool_accepts_an_array_of_names() {
    let fixture = build_test_tool(
        vec![
            fake_tool("mcp__notion__fetch"),
            fake_tool("mcp__notion__search"),
        ],
        &["mcp__notion__fetch", "mcp__notion__search"],
    );

    let result = fixture
        .tool_load
        .execute(
            serde_json::json!({"name": ["mcp__notion__fetch", "mcp__notion__search"]}),
            crate::tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("should return Ok");

    assert!(!result.is_error);
    let text = result.text_content();
    assert!(text.contains("# mcp__notion__fetch"), "{text}");
    assert!(text.contains("# mcp__notion__search"), "{text}");
    assert!(text.contains("schemas are"), "plural wording: {text}");
}

/// A batch must not lose the tools that did resolve just because one name was wrong: the
/// non-error result is what records them in the active set.
#[tokio::test]
async fn load_tool_batch_survives_one_bad_name() {
    let fixture = build_test_tool(vec![fake_tool("mcp__notion__fetch")], &[
        "mcp__notion__fetch",
    ]);

    let result = fixture
        .tool_load
        .execute(
            serde_json::json!({"name": ["mcp__notion__fetch", "nope"]}),
            crate::tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("should return Ok");

    assert!(!result.is_error, "one resolved, so the call succeeded");
    let text = result.text_content();
    assert!(text.contains("# mcp__notion__fetch"), "{text}");
    assert!(text.contains("'nope' is not registered"), "{text}");
}

/// Half-honoring an over-long batch while reporting plain success would leave the model
/// believing it holds schemas it has never seen.
#[tokio::test]
async fn load_tool_reports_names_dropped_by_the_cap() {
    let names: Vec<String> = (0..crate::tools::MAX_LOAD_TOOL_BATCH + 3)
        .map(|index| format!("tool_{index}"))
        .collect();
    let registered: Vec<Arc<dyn Tool>> = names.iter().map(|name| fake_tool(name)).collect();
    let deferred: Vec<&str> = names.iter().map(String::as_str).collect();
    let fixture = build_test_tool(registered, &deferred);

    let result = fixture
        .tool_load
        .execute(
            serde_json::json!({ "name": names }),
            crate::tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("should return Ok");

    assert!(!result.is_error);
    let text = result.text_content();
    assert!(text.contains("3 more were not"), "{text}");
    assert!(!text.contains("# tool_12"), "past the cap: {text}");
}

/// Dropping the `mcp__<server>__` prefix is the likeliest way to get a tool name wrong, and
/// pure edit distance would never suggest the right answer.
#[tokio::test]
async fn load_tool_suggests_the_namespaced_name() {
    let fixture = build_test_tool(vec![fake_tool("mcp__notion__fetch")], &[
        "mcp__notion__fetch",
    ]);

    let result = fixture
        .tool_load
        .execute(
            serde_json::json!({"name": "fetch"}),
            crate::tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("should return Ok");

    assert!(result.is_error);
    let text = result.text_content();
    assert!(
        text.contains("Did you mean `mcp__notion__fetch`?"),
        "{text}"
    );
}

#[tokio::test]
async fn load_tool_registry_dropped() {
    // The registry has gone while the `LoadToolTool` is still held somewhere.
    let mut fixture = build_test_tool(Vec::new(), &[]);
    fixture.tools.take();
    fixture.deferred.take();

    let result = fixture
        .tool_load
        .execute(
            serde_json::json!({"name": "anything"}),
            crate::tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("should return Ok with error tool_result");
    assert!(result.is_error);
    let text = result.text_content();
    assert!(text.contains("no longer available"));
}

fn load_tool_use(id: &str, target: &str) -> Message {
    Message {
        role: Role::Assistant,
        content: vec![ContentBlock::ToolUse {
            id: id.to_string(),
            name: crate::tools::LOAD_TOOL_NAME.to_string(),
            input: serde_json::json!({"name": target}),
            unparsed: None,
            provider_fields: None,
        }],
        provider_fields: None,
    }
}

fn load_tool_result(use_id: &str, is_error: bool) -> Message {
    Message {
        role: Role::User,
        content: vec![ContentBlock::ToolResult {
            tool_use_id: use_id.to_string(),
            content: vec![meka_base::conversation::ToolResultContent::Text {
                text: "ok".to_string(),
            }],
            is_error,
            display: None,
        }],
        provider_fields: None,
    }
}

#[test]
fn extract_loaded_tool_names_pure_appends() {
    let log = Conversation::from_vec(vec![
        load_tool_use("u1", "scratchpad_read"),
        load_tool_result("u1", false),
    ]);
    let loaded = crate::tools::load_tool::extract_loaded_tool_names_from_events(
        log.events(),
        meka_provider::DeferredToolDelivery::Appended,
    );
    assert!(loaded.iter().any(|name| name == "scratchpad_read"));
}

/// Load order, not registry order, is what makes the tools array append-only. A failed load
/// contributes nothing, and a repeat load must not move a name to the back.
#[test]
fn extract_loaded_tool_names_preserves_load_order() {
    let log = Conversation::from_vec(vec![
        load_tool_use("u1", "omega"),
        load_tool_result("u1", false),
        load_tool_use("u2", "alpha"),
        load_tool_result("u2", false),
        load_tool_use("u3", "broken"),
        load_tool_result("u3", true),
        load_tool_use("u4", "omega"),
        load_tool_result("u4", false),
    ]);
    assert_eq!(
        crate::tools::load_tool::extract_loaded_tool_names_from_events(
            log.events(),
            meka_provider::DeferredToolDelivery::Appended
        ),
        vec!["omega".to_string(), "alpha".to_string()]
    );
}

#[test]
fn extract_loaded_tool_names_recovers_snapshot_across_boundary() {
    // Pre-boundary: tool_load(scratchpad_read) succeeds. After the boundary swallows it, the
    // snapshot must restore scratchpad_read in the active set.
    let mut log = Conversation::new();
    log.append(load_tool_use("u1", "scratchpad_read"));
    log.append(load_tool_result("u1", false));

    let snapshot: std::collections::BTreeSet<String> =
        ["scratchpad_read".to_string()].into_iter().collect();
    log.replace_for_compaction(
        Message::user("[summary]"),
        Vec::new(),
        snapshot,
        Default::default(),
        CompactionRecord::for_test(),
    );

    let loaded = crate::tools::load_tool::extract_loaded_tool_names_from_events(
        log.events(),
        meka_provider::DeferredToolDelivery::Appended,
    );
    assert!(loaded.iter().any(|name| name == "scratchpad_read"));
}

#[test]
fn prune_compacted_events_drops_pre_boundary_log() {
    let mut log = Conversation::new();
    log.append(load_tool_use("u1", "scratchpad_read"));
    log.append(load_tool_result("u1", false));
    log.append(Message::user("m1"));

    let snapshot: std::collections::BTreeSet<String> =
        ["scratchpad_read".to_string()].into_iter().collect();
    log.replace_for_compaction(
        Message::user("[summary-1]"),
        vec![Message::user("tail-1")],
        snapshot.clone(),
        Default::default(),
        CompactionRecord::for_test(),
    );
    log.append(Message::assistant_text("m2"));
    log.replace_for_compaction(
        Message::user("[summary-2]"),
        vec![Message::user("tail-2")],
        snapshot,
        Default::default(),
        CompactionRecord::for_test(),
    );

    let view_before: Vec<String> = log.as_slice().iter().map(|m| m.text_content()).collect();
    let loaded_before = crate::tools::load_tool::extract_loaded_tool_names_from_events(
        log.events(),
        meka_provider::DeferredToolDelivery::Appended,
    );

    log.prune_compacted_events();

    // Materialized view and recovered tool set are unchanged.
    let view_after: Vec<String> = log.as_slice().iter().map(|m| m.text_content()).collect();
    assert_eq!(view_before, view_after);
    assert_eq!(
        loaded_before,
        crate::tools::load_tool::extract_loaded_tool_names_from_events(
            log.events(),
            meka_provider::DeferredToolDelivery::Appended
        )
    );
    assert!(
        crate::tools::load_tool::extract_loaded_tool_names_from_events(
            log.events(),
            meka_provider::DeferredToolDelivery::Appended
        )
        .iter()
        .any(|name| name == "scratchpad_read"),
        "deferred tool must survive the prune"
    );

    // The log now starts at the last boundary; nothing precedes it.
    assert!(matches!(
        log.events().first(),
        Some(Event::CompactBoundary { .. })
    ));
    let boundary_count = log
        .events()
        .iter()
        .filter(|e| matches!(e, Event::CompactBoundary { .. }))
        .count();
    assert_eq!(boundary_count, 1, "only the last boundary should remain");
}

/// A reference in a result is a load whichever tool answered, which is how `tool_search` loads
/// on a declaring wire. Across a boundary the deliveries part: an appending wire's array
/// carries the snapshot forward, a declaring wire's references went with the window, so only
/// the loads after it stand.
#[test]
fn extract_loaded_tool_names_reads_references_and_a_declaring_wire_forgets_them_at_a_boundary() {
    use meka_provider::DeferredToolDelivery;
    let mut log = Conversation::new();
    log.append(Message {
        role: Role::Assistant,
        content: vec![ContentBlock::ToolUse {
            id: "s1".to_string(),
            name: "tool_search".to_string(),
            input: serde_json::json!({"names": ["mcp__kv__alpha"]}),
            unparsed: None,
            provider_fields: None,
        }],
        provider_fields: None,
    });
    log.append(Message {
        role: Role::User,
        content: vec![ContentBlock::ToolResult {
            tool_use_id: "s1".to_string(),
            content: vec![ToolResultContent::ToolReference {
                tool_name: "mcp__kv__alpha".to_string(),
            }],
            is_error: false,
            display: None,
        }],
        provider_fields: None,
    });
    let before = extract(&log, DeferredToolDelivery::Appended);
    assert_eq!(before, vec!["mcp__kv__alpha"]);
    assert_eq!(extract(&log, DeferredToolDelivery::Searched), before);

    log.replace_for_compaction(
        Message::user("[summary]"),
        Vec::new(),
        ["mcp__kv__alpha", "mcp__kv__beta"]
            .into_iter()
            .map(str::to_string)
            .collect(),
        Default::default(),
        CompactionRecord::for_test(),
    );
    log.append(Message {
        role: Role::Assistant,
        content: vec![ContentBlock::ToolUse {
            id: "l1".to_string(),
            name: "tool_load".to_string(),
            input: serde_json::json!({"name": "mcp__kv__gamma"}),
            unparsed: None,
            provider_fields: None,
        }],
        provider_fields: None,
    });
    log.append(Message {
        role: Role::User,
        content: vec![ContentBlock::ToolResult {
            tool_use_id: "l1".to_string(),
            content: vec![ToolResultContent::Text {
                text: "loaded".to_string(),
            }],
            is_error: false,
            display: None,
        }],
        provider_fields: None,
    });
    assert_eq!(extract(&log, DeferredToolDelivery::Appended), vec![
        "mcp__kv__alpha",
        "mcp__kv__beta",
        "mcp__kv__gamma"
    ]);
    assert_eq!(extract(&log, DeferredToolDelivery::Referenced), vec![
        "mcp__kv__gamma"
    ]);
    assert_eq!(extract(&log, DeferredToolDelivery::Searched), vec![
        "mcp__kv__gamma"
    ]);

    fn extract(log: &Conversation, delivery: DeferredToolDelivery) -> Vec<String> {
        crate::tools::load_tool::extract_loaded_tool_names_from_events(log.events(), delivery)
    }
}

#[test]
fn extract_loaded_tool_names_pending_use_wiped_at_boundary() {
    // tool_load tool_use lives on one side of the boundary, its tool_result on the other; both
    // vanish from the materialized view, so the scanner must NOT count the pending pair across
    // the boundary.
    let mut log = Conversation::new();
    log.append(load_tool_use("u1", "scratchpad_read"));
    // No tool_result yet.
    log.replace_for_compaction(
        Message::user("[summary]"),
        vec![load_tool_result("u1", false)],
        Default::default(),
        Default::default(),
        CompactionRecord::for_test(),
    );

    let loaded = crate::tools::load_tool::extract_loaded_tool_names_from_events(
        log.events(),
        meka_provider::DeferredToolDelivery::Appended,
    );
    assert!(!loaded.iter().any(|name| name == "scratchpad_read"));
}

/// Resume reads the last boundary row and what follows, and nothing before it: the view it
/// produces is the one the whole log produces, and the boundary's own tool snapshot rides
/// along, since the rows that would have said which tools were loaded are exactly the ones
/// left behind.
#[tokio::test]
async fn a_resume_reads_from_the_last_boundary_and_sees_the_same_view() {
    use meka_base::conversation::{Conversation, Event, Message};

    let store = Store::for_test().await;
    let sid = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create session");
    let boundary = |summary: &str, tools: &[&str]| Event::CompactBoundary {
        summary: Message::user(summary),
        replaced_count: 2,
        record: meka_base::conversation::CompactionRecord::for_test(),
        loaded_tools_snapshot: tools.iter().map(|tool| tool.to_string()).collect(),
        checklist_snapshot: Default::default(),
    };
    for event in [
        Event::Append(Message::user("first")),
        Event::Append(Message::assistant_text("reply one")),
        boundary("[summary one]", &["mcp__a__x"]),
        Event::Append(Message::user("second")),
        Event::Append(Message::assistant_text("reply two")),
        boundary("[summary two]", &["mcp__b__y"]),
        Event::Append(Message::user("third")),
        Event::Append(Message::assistant_text("reply three")),
    ] {
        store
            .save_event(sid, &event, None)
            .await
            .expect("save event");
    }

    let whole = store.load_events(sid).await.expect("load events");
    let view = store.load_view_events(sid).await.expect("load view events");
    assert_eq!(whole.len(), 8);
    assert_eq!(view.len(), 3, "the last boundary and the two rows after it");
    assert!(
        matches!(&view[0], Event::CompactBoundary { summary, .. } if summary.text_content() == "[summary two]"),
        "the view opens on the last boundary: {view:?}"
    );
    let texts = |conversation: &Conversation| -> Vec<String> {
        conversation
            .as_slice()
            .iter()
            .map(Message::text_content)
            .collect()
    };
    assert_eq!(
        texts(&Conversation::from_events(view.clone())),
        texts(&Conversation::from_events(whole)),
    );
    assert_eq!(
        crate::tools::load_tool::extract_loaded_tool_names_from_events(
            &view,
            meka_provider::DeferredToolDelivery::Appended
        ),
        vec!["mcp__b__y".to_string()],
        "the boundary carries the loaded tools the dropped rows would have named"
    );

    // A session nobody has compacted reads whole.
    let plain = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create session");
    for event in [
        Event::Append(Message::user("only")),
        Event::Append(Message::assistant_text("reply")),
    ] {
        store
            .save_event(plain, &event, None)
            .await
            .expect("save event");
    }
    assert_eq!(store.load_view_events(plain).await.expect("view").len(), 2);
}

/// Compaction must not silently drop the deferred-tool active set. Pre-compaction, the model
/// loads a deferred fixture via `tool_load`; post-compaction, the
/// `Event::CompactBoundary::loaded_tools_snapshot` must keep the loaded tool in the API tools
/// array even though the pre-compaction `tool_load` rows have moved below the materialized
/// view's logical start.
#[tokio::test]
async fn compaction_preserves_loaded_tools_active_set() {
    use meka_base::{
        conversation::{Conversation, Event},
        permission::{Permission, SharedPermission},
    };
    use meka_store::Store;

    use crate::tools::{ToolRegistry, load_tool::extract_loaded_tool_names_from_events};

    let store = Store::for_test().await;
    let shared_permission = SharedPermission::new(
        Permission::Unrestricted,
        meka_base::permission::EnabledPermissions::ALL,
    );
    let shared_session_id = crate::session::SharedSessionId::default();
    let checklist = meka_base::checklist::SharedChecklist::default();
    let registry = ToolRegistry::build_default(
        &crate::session::SessionMaterials {
            providers: std::sync::Arc::new(meka_provider::ProviderRegistry::for_test(
                store.token_store(),
                &["test-profile"],
            )),
            core: crate::session::CoreMaterials {
                web_client: meka_base::config::WebClientConfig::default(),
                sandbox_enabled: true,
                sandbox_capability: meka_base::sandbox::detect(),
                sandbox_backend: meka_base::config::SandboxBackend::Landlock,
                backend_probe: meka_base::sandbox::BackendProbe::Missing {
                    reason: "test fixture".to_string(),
                },
                builtin_filter: meka_base::config::BuiltinToolFilter::default(),
                write_locks: meka_base::workspace::WriteLocks::default(),
                running_subagents: Default::default(),
                directories: meka_base::paths::Directories::new(None, None),
            },
            skills: meka_base::skills::SkillCache::for_root(None),
            skills_agent_managed: false,
            memories: meka_store::memory::MemoryStore::detached(),
            schedule: meka_base::config::ResolvedScheduleConfig::default(),
            background: meka_base::config::ResolvedBackgroundConfig::default(),
            ..crate::session::SessionMaterials::for_test(store)
        },
        &crate::session::SessionCells {
            session_id: shared_session_id,
            project: Default::default(),
            checklist,
            background_tasks: crate::background::BackgroundTasks::default(),
            ..crate::session::SessionCells::for_test(
                shared_permission,
                meka_base::workspace::cwd_for_test(),
                meka_base::workspace::roots_for_test(),
                std::sync::Arc::new(meka_base::frontend::SilentFrontend),
            )
        },
        &crate::session::AgentOptions::for_test(),
        crate::tools::subagent::no_children_for_test(),
    )
    .expect("default web client config should build cleanly");
    registry.register_deferred_fixture("fixture_deferred");

    // Pre-compaction: load fixture_deferred via tool_load.
    let mut log = Conversation::new();
    log.append(Message::user("question 1"));
    log.append(Message {
        role: Role::Assistant,
        content: vec![ContentBlock::ToolUse {
            id: "u1".to_string(),
            name: "tool_load".to_string(),
            input: serde_json::json!({"name": "fixture_deferred"}),
            unparsed: None,
            provider_fields: None,
        }],
        provider_fields: None,
    });
    log.append(Message {
        role: Role::User,
        content: vec![ContentBlock::ToolResult {
            tool_use_id: "u1".to_string(),
            content: vec![ToolResultContent::Text {
                text: "loaded".to_string(),
            }],
            is_error: false,
            display: None,
        }],
        provider_fields: None,
    });

    let pre_loaded = extract_loaded_tool_names_from_events(
        log.events(),
        meka_provider::DeferredToolDelivery::Appended,
    );
    assert!(pre_loaded.iter().any(|name| name == "fixture_deferred"));
    let pre_tools = registry.definitions_active_with_loaded(&pre_loaded);
    assert!(pre_tools.iter().any(|t| t.name == "fixture_deferred"));

    // Compact: the snapshot must carry the loaded set forward.
    log.replace_for_compaction(
        Message::user("[summary]"),
        vec![Message::user("question 2")],
        pre_loaded.iter().cloned().collect(),
        Default::default(),
        meka_base::conversation::CompactionRecord::for_test(),
    );

    // The materialized view shrank, but events are append-only.
    let post_loaded = extract_loaded_tool_names_from_events(
        log.events(),
        meka_provider::DeferredToolDelivery::Appended,
    );
    assert!(
        post_loaded.iter().any(|name| name == "fixture_deferred"),
        "compaction must preserve the loaded-tools active set via the snapshot"
    );

    // The active tool set the agent sends to the API still includes fixture_deferred
    // post-compaction.
    let post_tools = registry.definitions_active_with_loaded(&post_loaded);
    assert!(post_tools.iter().any(|t| t.name == "fixture_deferred"));

    // The post-compaction event log must have grown, never shrunk.
    let boundary_count = log
        .events()
        .iter()
        .filter(|e| matches!(e, Event::CompactBoundary { .. }))
        .count();
    assert_eq!(boundary_count, 1);
    let append_count = log
        .events()
        .iter()
        .filter(|e| matches!(e, Event::Append(_)))
        .count();
    // 3 pre-compaction Appends + 1 tail Append = 4.
    assert_eq!(append_count, 4);
}
