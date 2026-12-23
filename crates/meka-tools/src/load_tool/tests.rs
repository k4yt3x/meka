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
        _context: crate::ToolContext,
    ) -> Result<crate::ToolOutput> {
        Ok(crate::ToolOutput::text(String::new(), false))
    }
}

/// Test fixture: holds the registry so the handle inside `LoadToolTool` stays live for the
/// duration of a test. `take()` it to simulate registry teardown.
struct Fixture {
    registry: Option<crate::ToolRegistry>,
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
        crate::testing::shared_permission_for_test(),
    )
}

/// The fixture under a session at `permission`, for the callability lines.
fn build_test_tool_at(
    registered: Vec<Arc<dyn Tool>>,
    deferred_names: &[&str],
    permission: SharedPermission,
) -> Fixture {
    let registry = crate::ToolRegistry::for_test(registered);
    // The registry holds the `tool_load` a test runs, which is what leaves its deferred tools
    // deferred.
    if registry.get(LOAD_TOOL_NAME).is_none() {
        registry
            .register(described_tool(
                LOAD_TOOL_NAME,
                "Load schemas by exact tool name.",
            ))
            .expect("the name is free");
    }
    for name in deferred_names {
        registry.mark_deferred(name);
    }
    // No manager attached: these fixtures exercise the plain registry paths, so an unfindable
    // name must still produce the generic "not registered" message.
    let tool_load = registry.tool_load(permission);
    let tool_search = ToolSearchTool {
        tool_load: tool_load.clone(),
    };
    Fixture {
        registry: Some(registry),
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
        _context: crate::ToolContext,
    ) -> Result<crate::ToolOutput> {
        Ok(crate::ToolOutput::text(String::new(), false))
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
            crate::ToolContext::for_test(CancellationToken::new()),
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
    fixture
        .registry
        .as_ref()
        .expect("a live registry")
        .publish_profile(&published);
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
    fixture
        .registry
        .as_ref()
        .expect("a live registry")
        .publish_profile(&published);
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
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("answers");
    assert!(alone.is_error);
    let text = meka_base::conversation::ContentBlock::tool_result_text_content(&alone.content);
    assert_eq!(
        text,
        "Tool error: tool 'mcp_probe' is not available on this profile's backend."
    );

    let batch = fixture
        .tool_load
        .execute(
            serde_json::json!({"name": ["mcp_probe", "fixture_alpha"]}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("answers");
    assert!(!batch.is_error, "the other name still loads");
    let text = meka_base::conversation::ContentBlock::tool_result_text_content(&batch.content);
    assert!(text.contains(&rejected_name_refusal("mcp_probe")), "{text}");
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
            crate::ToolContext::for_test(CancellationToken::new()),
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
            crate::ToolContext::for_test(CancellationToken::new()),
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
            crate::ToolContext::for_test(CancellationToken::new()),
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
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("answers");
    assert!(output.is_error);
    assert!(references_in(&output).is_empty());
    let text = meka_base::conversation::ContentBlock::tool_result_text_content(&output.content);
    assert!(text.contains("fixture_missing"), "{text}");
    assert!(
        text.contains("Tool error: nothing was loaded") && text.contains("Call `tool_load` again"),
        "{text}"
    );

    let over_the_cap: Vec<String> = (0..=crate::MAX_LOAD_TOOL_BATCH)
        .map(|index| format!("fixture_{index}"))
        .collect();
    let many = build_test_tool(
        over_the_cap
            .iter()
            .map(|name| fake_tool(name))
            .chain([described_tool(SEARCH_TOOL_NAME, "Find a tool by keyword.")])
            .collect(),
        &over_the_cap.iter().map(String::as_str).collect::<Vec<_>>(),
    );
    deliver(&many, meka_provider::DeferredToolDelivery::Searched);
    let output = many
        .tool_search
        .execute(
            serde_json::json!({"names": over_the_cap}),
            crate::ToolContext::for_test(CancellationToken::new()),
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
        vec![
            fake_tool("fixture_alpha"),
            fake_tool("fixture_beta"),
            described_tool(SEARCH_TOOL_NAME, "Find a tool by keyword."),
        ],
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
                crate::ToolContext::for_test(CancellationToken::new()),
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
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("loads by name");
    assert_eq!(references_in(&named), vec!["fixture_alpha"]);
    let empty = fixture
        .tool_search
        .execute(
            serde_json::json!({"names": []}),
            crate::ToolContext::for_test(CancellationToken::new()),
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
    assert_eq!(
        output.text_content(),
        "Tool error: no tool matches 'kubernetes'."
    );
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
                crate::ToolContext::for_test(CancellationToken::new()),
            )
            .await;
        assert!(outcome.is_err());
    }
}

#[tokio::test]
async fn results_are_capped_and_the_rest_are_counted() {
    let tools: Vec<Arc<dyn Tool>> = (0..14)
        .map(|index| described_tool(&format!("mcp__s__widget_{index:02}"), "A widget."))
        .collect();
    let fixture = build_test_tool(tools, &[]);
    let text = search(&fixture, "widget").await.text_content();
    let shown = text.lines().filter(|line| line.starts_with("- **")).count();
    assert_eq!(shown, TOOL_SEARCH_MAX_RESULTS, "{text}");
    assert!(text.contains("4 more match; narrow the query."), "{text}");
}

#[tokio::test]
async fn a_result_says_whether_a_tool_is_callable_now_or_needs_loading() {
    let mut tools = ida_tools();
    tools.push(described_tool(
        LOAD_TOOL_NAME,
        "Load schemas by exact tool name.",
    ));
    let fixture = build_test_tool(tools, &["mcp__ida__xrefs_to"]);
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

/// A deferred match is told what shows its schema under the delivery, in words true there:
/// `tool_load` where a loaded schema joins the request or a reference stands for it,
/// `tool_load` showing it where no request ever holds it, the search item by name where that
/// loads.
#[tokio::test]
async fn a_deferred_match_is_told_what_shows_its_schema_under_the_delivery() {
    use DeferredToolDelivery::{Appended, Indirect, Referenced, Searched};
    let status = |delivery: DeferredToolDelivery| async move {
        let mut tools = ida_tools();
        tools.push(described_tool(SEARCH_TOOL_NAME, "Find a tool by keyword."));
        let fixture = build_test_tool(tools, &["mcp__ida__xrefs_to"]);
        deliver(&fixture, delivery);
        let (text, _) = load_answer(&fixture, "xrefs").await;
        status_of(&text, "mcp__ida__xrefs_to")
    };
    for delivery in [Appended, Referenced] {
        let status = status(delivery).await;
        assert!(
            status.ends_with(
                "deferred: use `tool_load` if its schema is absent from the API catalog"
            ),
            "{delivery:?}: {status}"
        );
    }
    let indirect = status(Indirect).await;
    assert!(
        indirect.ends_with("deferred: `tool_load` shows its schema"),
        "{indirect}"
    );
    let searched = status(Searched).await;
    assert!(
        searched.ends_with("deferred: `tool_search` loads it by name in `names`")
            && !searched.contains("tool_load"),
        "{searched}"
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
            crate::ToolContext::for_test(CancellationToken::new()),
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
            crate::ToolContext::for_test(CancellationToken::new()),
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

/// The level a search and a load state is the one a call is judged against: the
/// `[tools.tool_permissions]` override where the installation sets one, and not the tool's own.
#[tokio::test]
async fn a_search_and_a_load_state_the_level_an_override_sets() {
    let registry = crate::ToolRegistry::for_test_with_overrides(
        vec![described_tool("thing_read", "Read a thing.")],
        HashMap::from([("thing_read".to_string(), Permission::Unrestricted)]),
    );
    let tool_load = registry.tool_load(read_level());
    let fixture = Fixture {
        tool_search: ToolSearchTool {
            tool_load: tool_load.clone(),
        },
        tool_load,
        registry: Some(registry),
    };
    let refused =
        "is above your level (requires `unrestricted`, you are at `read`); a call is refused";

    let found = search(&fixture, "thing").await.text_content();
    assert!(
        found.contains("**thing_read** (level `unrestricted`)"),
        "{found}"
    );
    assert_eq!(status_of(&found, "thing_read"), refused, "{found}");
    let (loaded, _) = load_answer(&fixture, "thing_read").await;
    assert!(loaded.contains(refused), "{loaded}");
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
            crate::ToolContext::for_test(CancellationToken::new()),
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
            crate::ToolContext::for_test(CancellationToken::new()),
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
            crate::ToolContext::for_test(CancellationToken::new()),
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
            crate::ToolContext::for_test(CancellationToken::new()),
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

/// One load of `names` through the fixture's `tool_load`, as text.
async fn load_text(fixture: &Fixture, names: serde_json::Value) -> String {
    let output = fixture
        .tool_load
        .execute(
            serde_json::json!({"name": names}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("a load answers");
    assert!(
        references_in(&output).is_empty(),
        "a load that answers in text carries no reference"
    );
    output.text_content()
}

/// Where a loaded tool is called through `tool_call`, a load answers with the schema as text, as
/// on a wire that appends, and promises no schema on a later request, since none joins the array.
/// How the tool is called is the discovery text's to say, so the load says nothing of `tool_call`.
#[tokio::test]
async fn a_load_on_an_indirect_wire_shows_the_schema_and_promises_none_in_a_request() {
    let tools = || vec![fake_tool("mcp__kv__fetch"), fake_tool("file_read")];
    let indirect = build_test_tool(tools(), &["mcp__kv__fetch"]);
    deliver(&indirect, DeferredToolDelivery::Indirect);
    let shown = load_text(&indirect, serde_json::json!("mcp__kv__fetch")).await;
    assert!(
        shown.contains("## Schema") && shown.contains("\"url\""),
        "{shown}"
    );
    assert!(!shown.contains("next model request"), "{shown}");
    assert!(!shown.contains("`tool_call`"), "{shown}");
    assert!(
        shown.contains("Loading does not grant permission to execute."),
        "{shown}"
    );

    let appending = build_test_tool(tools(), &["mcp__kv__fetch"]);
    deliver(&appending, DeferredToolDelivery::Appended);
    let appended = load_text(&appending, serde_json::json!("mcp__kv__fetch")).await;
    assert!(appended.contains("next model request"), "{appended}");
}

/// A load promises a schema on the next request only where one joins it: a deferred tool loaded
/// on a wire that appends. A load of tools already active says where they are and promises
/// nothing, on that wire and on one that loads by reference alike.
#[tokio::test]
async fn a_load_promises_a_schema_in_the_next_request_only_where_one_joins_it() {
    use DeferredToolDelivery::{Appended, Referenced, Searched};
    let tools = || vec![fake_tool("mcp__kv__fetch"), fake_tool("file_read")];
    let load = |delivery: DeferredToolDelivery, names: serde_json::Value| async move {
        let fixture = build_test_tool(tools(), &["mcp__kv__fetch"]);
        deliver(&fixture, delivery);
        load_text(&fixture, names).await
    };
    let both = load(Appended, serde_json::json!(["mcp__kv__fetch", "file_read"])).await;
    assert!(both.contains("next model request"), "{both}");
    for delivery in [Appended, Referenced, Searched] {
        let active = load(delivery, serde_json::json!("file_read")).await;
        assert!(
            active.contains("already in the API catalog"),
            "{delivery:?}: {active}"
        );
        assert!(
            !active.contains("next model request"),
            "{delivery:?}: {active}"
        );
        assert!(
            active.contains("Loading does not grant permission to execute."),
            "{delivery:?}: {active}"
        );
    }
}

/// `tool_search` is described in words that are true under the delivery: a search finds and
/// `tool_load` loads where a loaded schema joins the request, `tool_load` shows the schema where
/// none ever does, a search loads what it finds where the endpoint expands references, and the
/// endpoint's own search item finds and loads by name.
#[test]
fn tool_search_is_described_in_words_true_under_the_delivery() {
    use DeferredToolDelivery::{Appended, Indirect, Referenced, Searched};
    let described = |delivery| search_definition(delivery).description;
    let appended = described(Appended);
    assert!(
        appended.contains("`tool_load`") && appended.contains("absent from the API catalog"),
        "{appended}"
    );
    let indirect = described(Indirect);
    assert!(
        indirect.contains("`tool_load` shows") && !indirect.contains("API catalog"),
        "{indirect}"
    );
    let referenced = described(Referenced);
    assert!(
        referenced.ends_with("A deferred tool it finds is loaded and becomes callable."),
        "{referenced}"
    );
    let searched = described(Searched);
    assert!(searched.contains("load them by exact name"), "{searched}");
    for delivery in [Appended, Indirect, Referenced] {
        let parameters = search_definition(delivery).parameters;
        assert!(
            parameters["properties"].get("names").is_none()
                && parameters["required"] == serde_json::json!(["query"]),
            "{delivery:?}: {parameters}"
        );
    }
    let item = search_definition(Searched).parameters;
    assert!(
        item["properties"].get("names").is_some() && item.get("required").is_none(),
        "{item}"
    );
}

/// A miss points the model only at tools a request carries: the advice to search names
/// `tool_search` where the registry holds it, and nothing where a filter or a scope withholds it.
#[tokio::test]
async fn a_miss_points_at_no_discovery_tool_the_request_does_not_carry() {
    let with_search = discovery_fixture(DeferredToolDelivery::Appended);
    let (said, _) = load_answer(&with_search, "nothing_like_it").await;
    assert!(said.contains("search with `tool_search`"), "{said}");

    let without_search = build_test_tool(
        vec![
            fake_tool("mcp__kv__fetch"),
            described_tool(LOAD_TOOL_NAME, "Load schemas by exact tool name."),
        ],
        &["mcp__kv__fetch"],
    );
    deliver(&without_search, DeferredToolDelivery::Appended);
    let (said, _) = load_answer(&without_search, "nothing_like_it").await;
    assert!(said.contains("is not registered"), "{said}");
    assert!(!said.contains("tool_search"), "{said}");
}

/// The three discovery tools as a registry holds them, beside one deferred tool to find.
fn discovery_fixture(delivery: DeferredToolDelivery) -> Fixture {
    let fixture = build_test_tool(
        vec![
            fake_tool("mcp__kv__fetch"),
            described_tool(CALL_TOOL_NAME, "Call a deferred tool by its exact name."),
            described_tool(LOAD_TOOL_NAME, "Load schemas by exact tool name."),
            described_tool(SEARCH_TOOL_NAME, "Search every registered tool by keyword."),
        ],
        &["mcp__kv__fetch"],
    );
    deliver(&fixture, delivery);
    fixture
}

/// What a load of `name` is answered with, as text, and whether it failed.
async fn load_answer(fixture: &Fixture, name: &str) -> (String, bool) {
    let output = fixture
        .tool_load
        .execute(
            serde_json::json!({"name": name}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("answers");
    (
        meka_base::conversation::ContentBlock::tool_result_text_content(&output.content),
        output.is_error,
    )
}

/// A discovery tool the delivery does not show the model is in no request, so a search does
/// not return it, a miss does not suggest it, and a load of it fails with what to do in its
/// place, never with "already in the API catalog": `tool_call` wherever a loaded tool is called
/// by its own name, and `tool_load` where the wire's own search item loads. Where the delivery
/// shows the tool, all three answer with it.
#[tokio::test]
async fn a_discovery_tool_the_delivery_does_not_show_is_neither_found_nor_loaded() {
    use DeferredToolDelivery::{Appended, Indirect, Referenced, Searched};
    let listed = |text: &str, name: &str| text.contains(&format!("- **{name}**"));

    for delivery in [Appended, Referenced, Searched] {
        let fixture = discovery_fixture(delivery);
        let found = search(&fixture, "call a deferred tool").await;
        let text = meka_base::conversation::ContentBlock::tool_result_text_content(&found.content);
        assert!(!listed(&text, CALL_TOOL_NAME), "{delivery:?}: {text}");

        let (text, failed) = load_answer(&fixture, CALL_TOOL_NAME).await;
        assert!(failed, "{delivery:?}: {text}");
        assert!(
            text.contains("by its own name") && !text.contains("API catalog"),
            "{delivery:?}: {text}"
        );

        let (text, _) = load_answer(&fixture, "tool_cal").await;
        assert!(!text.contains(CALL_TOOL_NAME), "{delivery:?}: {text}");
    }

    let fixture = discovery_fixture(Indirect);
    let found = search(&fixture, "call a deferred tool").await;
    let text = meka_base::conversation::ContentBlock::tool_result_text_content(&found.content);
    assert!(listed(&text, CALL_TOOL_NAME), "{text}");
    let (text, failed) = load_answer(&fixture, CALL_TOOL_NAME).await;
    assert!(
        !failed && text.contains("already in the API catalog"),
        "{text}"
    );
    let (text, _) = load_answer(&fixture, "tool_cal").await;
    assert!(text.contains(CALL_TOOL_NAME), "{text}");

    let fixture = discovery_fixture(Searched);
    let (text, failed) = load_answer(&fixture, LOAD_TOOL_NAME).await;
    assert!(failed, "{text}");
    assert!(
        text.contains("`tool_search`") && !text.contains("API catalog"),
        "{text}"
    );
    let (text, failed) = load_answer(&fixture, SEARCH_TOOL_NAME).await;
    assert!(
        !failed && text.contains("already in the API catalog"),
        "{text}"
    );
    let appending = discovery_fixture(Appended);
    let (text, failed) = load_answer(&appending, LOAD_TOOL_NAME).await;
    assert!(
        !failed && text.contains("already in the API catalog"),
        "{text}"
    );
}

/// The schema a load shows is the one the array would declare: Meka's `background` property is
/// in it for a tool that can run in the background while the registry offers the property, and
/// for no other tool and at no other time.
#[tokio::test]
async fn a_load_shows_a_schema_as_the_array_declares_it() {
    let fixture = build_test_tool(
        vec![
            Arc::new(crate::FixtureDeferredTool {
                name: "mcp__kv__slow".to_string(),
            }),
            fake_tool("mcp__kv__fetch"),
        ],
        &["mcp__kv__slow", "mcp__kv__fetch"],
    );
    let offers = |text: &str| text.contains("\"background\"");
    assert!(!offers(
        &load_text(&fixture, serde_json::json!("mcp__kv__slow")).await
    ));

    fixture
        .tool_load
        .background_enabled
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let detachable = load_text(&fixture, serde_json::json!("mcp__kv__slow")).await;
    assert!(offers(&detachable), "{detachable}");
    let inline_only = load_text(&fixture, serde_json::json!("mcp__kv__fetch")).await;
    assert!(!offers(&inline_only), "{inline_only}");
}

/// A `tool_call` is read as the call it names, with the arguments it carries or an empty object;
/// one that names nothing, names itself or carries arguments that are not an object is read as no
/// call, whatever a recorded one holds, and so is a call of any other tool. A key beside
/// `arguments` changes nothing of what the call names: what the door makes of it is the
/// registry's to say.
#[test]
fn a_tool_call_is_read_as_the_call_it_names() {
    let read = |name: &str, input: serde_json::Value| {
        named_call(name, &input).map(|named| (named.name.to_string(), named.arguments()))
    };
    let fetch = |arguments: serde_json::Value| Some(("mcp__kv__fetch".to_string(), arguments));
    assert_eq!(
        read(
            CALL_TOOL_NAME,
            serde_json::json!({"name": "mcp__kv__fetch", "arguments": {"key": "a"}})
        ),
        fetch(serde_json::json!({"key": "a"}))
    );
    for absent in [
        serde_json::json!({"name": "mcp__kv__fetch"}),
        serde_json::json!({"name": "mcp__kv__fetch", "arguments": null}),
    ] {
        assert_eq!(read(CALL_TOOL_NAME, absent), fetch(serde_json::json!({})));
    }
    for names_none in [
        serde_json::json!({}),
        serde_json::json!({"name": "", "arguments": {}}),
        serde_json::json!({"name": 7, "arguments": {}}),
        serde_json::json!({"name": CALL_TOOL_NAME, "arguments": {}}),
        serde_json::json!({"name": "mcp__kv__fetch", "arguments": "{}"}),
        serde_json::json!({"name": "mcp__kv__fetch", "arguments": [1]}),
        serde_json::json!({"arguments": {}, "background": true}),
    ] {
        assert_eq!(
            read(CALL_TOOL_NAME, names_none.clone()),
            None,
            "{names_none}"
        );
    }
    assert_eq!(
        read(
            CALL_TOOL_NAME,
            serde_json::json!({
                "name": "mcp__kv__fetch",
                "arguments": {"key": "a"},
                "background": true,
                "scratchpad": "out",
            })
        ),
        fetch(serde_json::json!({"key": "a"}))
    );
    assert_eq!(
        read(
            LOAD_TOOL_NAME,
            serde_json::json!({"name": "mcp__kv__fetch", "arguments": {}})
        ),
        None
    );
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
            crate::ToolContext::for_test(CancellationToken::new()),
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
            crate::ToolContext::for_test(CancellationToken::new()),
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
            crate::ToolContext::for_test(CancellationToken::new()),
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
    let names: Vec<String> = (0..crate::MAX_LOAD_TOOL_BATCH + 3)
        .map(|index| format!("tool_{index}"))
        .collect();
    let registered: Vec<Arc<dyn Tool>> = names.iter().map(|name| fake_tool(name)).collect();
    let deferred: Vec<&str> = names.iter().map(String::as_str).collect();
    let fixture = build_test_tool(registered, &deferred);

    let result = fixture
        .tool_load
        .execute(
            serde_json::json!({ "name": names }),
            crate::ToolContext::for_test(CancellationToken::new()),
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
            crate::ToolContext::for_test(CancellationToken::new()),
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
    fixture.registry.take();

    let result = fixture
        .tool_load
        .execute(
            serde_json::json!({"name": "anything"}),
            crate::ToolContext::for_test(CancellationToken::new()),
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
            name: crate::LOAD_TOOL_NAME.to_string(),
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

/// The tools `messages` load on a wire that appends.
fn loaded_by(messages: Vec<Message>) -> Vec<String> {
    loaded_tool_names(
        &Conversation::from_vec(messages),
        DeferredToolDelivery::Appended,
    )
}

/// The scanner has one name. A call under any other name, however close, loads nothing: a
/// store's history carries the meta-tool under the one name the ledger gives it, so nothing
/// here tolerates a second spelling.
#[test]
fn a_call_under_any_other_name_loads_nothing() {
    let loaded = vec![
        load_tool_use("u1", "scratchpad_read"),
        load_tool_result("u1", false),
    ];
    assert_eq!(loaded_by(loaded.clone()), ["scratchpad_read"]);

    let mut other = loaded;
    let ContentBlock::ToolUse { name, .. } = &mut other[0].content[0] else {
        panic!("the first block is the call");
    };
    *name = "not_the_loader".to_string();
    assert!(loaded_by(other).is_empty());
}

/// A call loads once its own result has come: nothing is loaded by a call still waiting, or by the
/// result of another.
#[test]
fn a_load_waits_for_the_result_of_its_own_call() {
    let waiting = vec![load_tool_use("u1", "scratchpad_read")];
    let mut answered_for_another = waiting.clone();
    answered_for_another.push(load_tool_result("u_other", false));
    for messages in [Vec::new(), waiting, answered_for_another] {
        assert!(loaded_by(messages.clone()).is_empty(), "{messages:?}");
    }
}

/// A batch loads every name it asks for, and a call whose `name` holds no name loads none, though
/// its result did not fail.
#[test]
fn a_load_records_the_names_its_call_asked_for() {
    for (input, loaded) in [
        (serde_json::json!({"name": ["alpha", "beta"]}), vec![
            "alpha", "beta",
        ]),
        (serde_json::json!({}), Vec::new()),
        (serde_json::json!({"name": 7}), Vec::new()),
        (serde_json::json!({"name": [7, false]}), Vec::new()),
    ] {
        let mut call = load_tool_use("u1", "");
        let ContentBlock::ToolUse { input: asked, .. } = &mut call.content[0] else {
            panic!("the first block is the call");
        };
        *asked = input.clone();
        let names = loaded_by(vec![call, load_tool_result("u1", false)]);
        assert_eq!(names, loaded, "{input}");
    }
}

/// The calls of one message are answered in one message, in whatever order they finished and among
/// the calls of other tools, so each is paired with its result by id and not by its place.
#[test]
fn calls_of_one_message_are_paired_with_their_results_by_id() {
    let in_one = |messages: Vec<Message>| Message {
        role: messages[0].role,
        content: messages
            .into_iter()
            .flat_map(|message| message.content)
            .collect(),
        provider_fields: None,
    };
    let mut other = load_tool_use("u1", "ignored");
    let ContentBlock::ToolUse { name, .. } = &mut other.content[0] else {
        panic!("the first block is the call");
    };
    *name = "file_read".to_string();
    let calls = in_one(vec![
        other,
        load_tool_use("u2", "scratchpad_read"),
        load_tool_use("u3", "missing"),
        load_tool_use("u4", "scratchpad_edit"),
    ]);
    let results = in_one(vec![
        load_tool_result("u4", false),
        load_tool_result("u1", false),
        load_tool_result("u3", true),
        load_tool_result("u2", false),
    ]);
    assert_eq!(loaded_by(vec![calls, results]), [
        "scratchpad_edit",
        "scratchpad_read"
    ]);
}

/// Load order, not registry order, is what makes the tools array append-only. A failed load
/// contributes nothing, and a repeat load must not move a name to the back.
#[test]
fn loads_keep_the_order_they_were_made_in() {
    let loaded = loaded_by(vec![
        load_tool_use("u1", "omega"),
        load_tool_result("u1", false),
        load_tool_use("u2", "alpha"),
        load_tool_result("u2", false),
        load_tool_use("u3", "broken"),
        load_tool_result("u3", true),
        load_tool_use("u4", "omega"),
        load_tool_result("u4", false),
    ]);
    assert_eq!(loaded, ["omega", "alpha"]);
}

/// A boundary replaces the exchange that loaded a tool, and its snapshot still says it is loaded.
#[test]
fn a_boundary_s_snapshot_keeps_what_was_loaded_ahead_of_it() {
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

    assert_eq!(loaded_tool_names(&log, DeferredToolDelivery::Appended), [
        "scratchpad_read"
    ]);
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
    let loaded_before =
        crate::load_tool::loaded_tool_names(&log, meka_provider::DeferredToolDelivery::Appended);

    log.prune_compacted_events();

    // Materialized view and recovered tool set are unchanged.
    let view_after: Vec<String> = log.as_slice().iter().map(|m| m.text_content()).collect();
    assert_eq!(view_before, view_after);
    assert_eq!(
        loaded_before,
        crate::load_tool::loaded_tool_names(&log, meka_provider::DeferredToolDelivery::Appended)
    );
    assert!(
        crate::load_tool::loaded_tool_names(&log, meka_provider::DeferredToolDelivery::Appended)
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

/// A reference in a result of the search item is a load, which is how `tool_search` loads where
/// that item declares. Across a boundary the deliveries part: an appending wire's array carries
/// the snapshot forward, while under every other delivery the reference or the schema text went
/// with the window, so only the loads after it stand, each in the form its delivery reads.
#[test]
fn only_a_wire_that_appends_keeps_a_load_past_a_boundary() {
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
    log.append(Message {
        role: Role::Assistant,
        content: vec![ContentBlock::ToolUse {
            id: "s2".to_string(),
            name: "tool_search".to_string(),
            input: serde_json::json!({"names": ["mcp__kv__delta"]}),
            unparsed: None,
            provider_fields: None,
        }],
        provider_fields: None,
    });
    log.append(Message {
        role: Role::User,
        content: vec![ContentBlock::ToolResult {
            tool_use_id: "s2".to_string(),
            content: vec![ToolResultContent::ToolReference {
                tool_name: "mcp__kv__delta".to_string(),
            }],
            is_error: false,
            display: None,
        }],
        provider_fields: None,
    });
    assert_eq!(extract(&log, DeferredToolDelivery::Appended), vec![
        "mcp__kv__alpha",
        "mcp__kv__beta",
        "mcp__kv__gamma",
        "mcp__kv__delta"
    ]);
    // A load answered with text is one where the text is the schema, and one answered by
    // reference where the wire expands it.
    assert_eq!(extract(&log, DeferredToolDelivery::Referenced), vec![
        "mcp__kv__delta"
    ]);
    assert_eq!(extract(&log, DeferredToolDelivery::Searched), vec![
        "mcp__kv__delta"
    ]);
    assert_eq!(extract(&log, DeferredToolDelivery::Indirect), vec![
        "mcp__kv__gamma"
    ]);

    fn extract(log: &Conversation, delivery: DeferredToolDelivery) -> Vec<String> {
        crate::load_tool::loaded_tool_names(log, delivery)
    }
}

/// A load a repair takes out of the view is forgotten where the loaded schema sat in the window:
/// a rewind past the exchange and a repair that empties it both leave the tool unloaded, while
/// one that puts the result back beside the call it left keeps the load. On a wire that appends
/// the array still declares the tool, so no repair unloads it.
#[test]
fn a_repair_forgets_the_loads_it_took_out_of_the_view_except_on_a_wire_that_appends() {
    use meka_provider::DeferredToolDelivery::{Appended, Indirect, Referenced, Searched};
    // A load as `delivery` records it: a reference where the wire expands one, from the search
    // item where only its result declares, and text elsewhere.
    let exchange = |delivery: DeferredToolDelivery, id: &str, target: &str| {
        let mut call = load_tool_use(id, target);
        let mut result = load_tool_result(id, false);
        if delivery.loads_by_reference()
            && let ContentBlock::ToolResult { content, .. } = &mut result.content[0]
        {
            *content = vec![ToolResultContent::ToolReference {
                tool_name: target.to_string(),
            }];
        }
        if delivery.loads_by_search()
            && let ContentBlock::ToolUse { name, input, .. } = &mut call.content[0]
        {
            *name = crate::SEARCH_TOOL_NAME.to_string();
            *input = serde_json::json!({"names": [target]});
        }
        (call, result)
    };
    let extract = |log: &Conversation, delivery| crate::load_tool::loaded_tool_names(log, delivery);
    // The log with one load, then: rewound past it, emptied in place, its result put back, and
    // rewound with another tool loaded after.
    let logs = |delivery: DeferredToolDelivery| {
        let loaded = || {
            let mut log = Conversation::new();
            log.append(Message::user("go"));
            let (call, result) = exchange(delivery, "u1", "mcp__kv__alpha");
            log.append(call);
            log.append(result);
            log
        };
        let mut rewound = loaded();
        rewound.replace_tail(2, Vec::new());
        let mut emptied = loaded();
        let (mut call, _) = exchange(delivery, "u1", "mcp__kv__alpha");
        if let ContentBlock::ToolUse { input, .. } = &mut call.content[0] {
            *input = serde_json::json!({});
        }
        emptied.replace_tail(2, vec![call, load_tool_result("u1", true)]);
        let mut put_back = loaded();
        put_back.replace_tail(1, vec![exchange(delivery, "u1", "mcp__kv__alpha").1]);
        let mut loaded_again = loaded();
        loaded_again.replace_tail(2, Vec::new());
        let (call, result) = exchange(delivery, "u2", "mcp__kv__beta");
        loaded_again.append(call);
        loaded_again.append(result);
        (loaded(), rewound, emptied, put_back, loaded_again)
    };

    for delivery in [Referenced, Searched, Indirect] {
        let (loaded, rewound, emptied, put_back, loaded_again) = logs(delivery);
        assert_eq!(extract(&loaded, delivery), ["mcp__kv__alpha"]);
        assert!(extract(&rewound, delivery).is_empty(), "{delivery:?}");
        assert!(extract(&emptied, delivery).is_empty(), "{delivery:?}");
        assert_eq!(
            extract(&put_back, delivery),
            ["mcp__kv__alpha"],
            "{delivery:?}"
        );
        assert_eq!(
            extract(&loaded_again, delivery),
            ["mcp__kv__beta"],
            "{delivery:?}"
        );
    }
    let (_, rewound, emptied, put_back, loaded_again) = logs(Appended);
    for log in [&rewound, &emptied, &put_back] {
        assert_eq!(extract(log, Appended), ["mcp__kv__alpha"]);
    }
    assert_eq!(extract(&loaded_again, Appended), [
        "mcp__kv__alpha",
        "mcp__kv__beta"
    ]);
}

/// Where a loaded tool does not join the array, a batch with a name that does not resolve, or
/// one past the cap, loads nothing: it fails, shows no schema and records no name, so a tool
/// that appears later was never counted as loaded. A batch that resolves whole loads. On a wire
/// that appends the rest of the batch loads, and every name the call asked for is recorded.
#[tokio::test]
async fn a_batch_that_cannot_be_answered_whole_loads_nothing_where_no_load_joins_the_array() {
    use meka_provider::DeferredToolDelivery::{Appended, Indirect};
    let answer = |delivery: DeferredToolDelivery, names: Vec<String>| async move {
        let fixture = build_test_tool(
            vec![fake_tool("mcp__kv__fetch"), fake_tool("file_read")],
            &["mcp__kv__fetch"],
        );
        deliver(&fixture, delivery);
        let input = serde_json::json!({"name": names});
        let output = fixture
            .tool_load
            .execute(
                input.clone(),
                crate::ToolContext::for_test(CancellationToken::new()),
            )
            .await
            .expect("answers");
        let events = [
            Event::Append(Message {
                role: Role::Assistant,
                content: vec![ContentBlock::ToolUse {
                    id: "l1".to_string(),
                    name: LOAD_TOOL_NAME.to_string(),
                    input,
                    unparsed: None,
                    provider_fields: None,
                }],
                provider_fields: None,
            }),
            Event::Append(Message {
                role: Role::User,
                content: vec![ContentBlock::ToolResult {
                    tool_use_id: "l1".to_string(),
                    content: output.content.clone(),
                    is_error: output.is_error,
                    display: None,
                }],
                provider_fields: None,
            }),
        ];
        (
            output.text_content(),
            output.is_error,
            crate::load_tool::loaded_tool_names(
                &Conversation::from_events(events.to_vec()),
                delivery,
            ),
        )
    };
    let names = |names: &[&str]| names.iter().map(|name| (*name).to_string()).collect();
    let past_the_cap = || {
        std::iter::once("mcp__kv__fetch".to_string())
            .chain((0..crate::MAX_LOAD_TOOL_BATCH).map(|index| format!("mcp__kv__more_{index}")))
            .collect::<Vec<_>>()
    };

    let (said, failed, recorded) =
        answer(Indirect, names(&["mcp__kv__fetch", "mcp__kv__nope"])).await;
    assert!(failed, "{said}");
    assert!(
        said.contains("nothing was loaded")
            && said.contains("mcp__kv__nope")
            && !said.contains("## Schema"),
        "{said}"
    );
    assert!(recorded.is_empty(), "{recorded:?}");

    let (said, failed, recorded) = answer(Indirect, past_the_cap()).await;
    assert!(failed && said.contains("nothing was loaded"), "{said}");
    assert!(recorded.is_empty(), "{recorded:?}");

    let (said, failed, recorded) = answer(Indirect, names(&["mcp__kv__fetch", "file_read"])).await;
    assert!(!failed && said.contains("## Schema"), "{said}");
    assert_eq!(recorded, ["mcp__kv__fetch", "file_read"]);

    let (said, failed, recorded) =
        answer(Appended, names(&["mcp__kv__fetch", "mcp__kv__nope"])).await;
    assert!(!failed && said.contains("## Schema"), "{said}");
    assert_eq!(recorded, ["mcp__kv__fetch", "mcp__kv__nope"]);
}

/// A call on one side of a boundary with its result on the other is a pair the view does not hold,
/// so it loads nothing.
#[test]
fn a_call_a_boundary_parts_from_its_result_loads_nothing() {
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

    assert!(loaded_tool_names(&log, DeferredToolDelivery::Appended).is_empty());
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
            .save_event_marking_inbox(sid, &event, &[], None)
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
        crate::load_tool::loaded_tool_names(
            &Conversation::from_events(view.to_vec()),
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
            .save_event_marking_inbox(plain, &event, &[], None)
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

    use crate::{ToolRegistry, load_tool::loaded_tool_names};

    let store = Store::for_test().await;
    let shared_permission = SharedPermission::new(
        Permission::Unrestricted,
        meka_base::permission::EnabledPermissions::ALL,
    );
    let shared_session_id = crate::session::SharedSessionId::default();
    let checklist = meka_base::checklist::SharedChecklist::default();
    let registry = ToolRegistry::build_default_for_test(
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
            )
        },
        &crate::session::AgentOptions::for_test(),
        crate::subagent::no_children_for_test(),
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

    let pre_loaded = loaded_tool_names(&log, meka_provider::DeferredToolDelivery::Appended);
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
    let post_loaded = loaded_tool_names(&log, meka_provider::DeferredToolDelivery::Appended);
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
