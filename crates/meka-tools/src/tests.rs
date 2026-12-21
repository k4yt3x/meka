use meka_base::ports::{EngineEvent, Events, testing::Recorder};
use meka_store::Store;

use super::{
    BUILTINS_WITHOUT_ARGUMENTS, builtin_primary_param, primary_param_answers_for_schema,
    resolve_primary_param,
};

/// A live view is open on a call only while it runs inline: once detached, its call returned,
/// and an id sent on would name whatever the id names next.
#[test]
fn a_call_has_a_live_view_only_while_it_runs_inline() {
    let mut context = super::ToolContext::for_test(tokio_util::sync::CancellationToken::new());
    assert_eq!(context.live_call_id(), None, "a call no model made");
    context.tool_call_id = Some("call-1".to_string());
    assert_eq!(context.live_call_id(), Some("call-1"));
    context.task_id = Some("7f3a1c22".to_string());
    assert_eq!(context.live_call_id(), None);
}

/// A tool with no start step refuses `background` where the flag is consumed, not only by
/// leaving it out of the schema: a model that generalizes it would otherwise get a call that
/// records its effect before it has happened. A tool with one detaches, and `false` is no ask.
#[test]
fn only_a_tool_with_a_start_step_detaches() {
    struct Quick;
    #[async_trait::async_trait]
    impl super::Tool for Quick {
        fn definition(&self) -> meka_provider::ToolDefinition {
            meka_provider::ToolDefinition::new(
                "quick".to_string(),
                "test".to_string(),
                serde_json::json!({"type": "object", "properties": {}}),
            )
        }

        fn required_permission(&self) -> meka_base::permission::Permission {
            meka_base::permission::Permission::Read
        }

        async fn execute(
            &self,
            _input: serde_json::Value,
            _context: super::ToolContext,
        ) -> meka_base::error::Result<super::ToolOutput> {
            Ok(super::ToolOutput::text("ok".to_string(), false))
        }
    }
    let quick = Quick;
    let definition = super::Tool::definition(&quick);
    let refused = super::admit_arguments(
        &quick,
        &definition,
        &serde_json::json!({"background": true}),
        None,
    );
    assert!(
        matches!(refused, Err(ref output) if output.is_error && output.text_content().contains("`quick` cannot run in the background")),
        "{refused:?}"
    );
    let (_, detach) = super::admit_arguments(
        &quick,
        &definition,
        &serde_json::json!({"background": false}),
        None,
    )
    .expect("not asking is no ask");
    assert!(!detach);
    let detachable = super::DetachableForTest(std::sync::Arc::new(Quick));
    let (input, detach) = super::admit_arguments(
        &detachable,
        &definition,
        &serde_json::json!({"background": true}),
        None,
    )
    .expect("a tool with a start step detaches");
    assert!(detach);
    assert_eq!(input, serde_json::json!({}));
}

/// `background` rides on exactly the tools with a start step, and among the built-ins a
/// session holds those are the ones whose call can outlast a round: a tool whose effect is
/// read back from its recorded result, or whose call takes milliseconds, never offers it and
/// refuses it.
#[tokio::test]
async fn background_rides_on_exactly_the_tools_with_a_start_step() {
    let registry = tool_registry_for_test().await;
    registry.enable_background();
    let names: Vec<String> = super::registry::BUILTIN_TOOL_NAMES
        .iter()
        .filter(|name| registry.get(name).is_some())
        .map(|name| name.to_string())
        .collect();
    let detachable: Vec<&str> = names
        .iter()
        .map(String::as_str)
        .filter(|name| {
            registry
                .get(name)
                .is_some_and(|tool| tool.as_detachable().is_some())
        })
        .collect();
    assert_eq!(detachable, ["shell_execute", "web_fetch"]);
    let active = registry.active_tools(&names);
    let mut offered = 0;
    for definition in active
        .definitions
        .iter()
        .chain(&active.deferred_definitions)
    {
        let detaches = registry
            .get(&definition.name)
            .is_some_and(|tool| tool.as_detachable().is_some());
        assert_eq!(
            definition.parameters["properties"]
                .get(super::BACKGROUND_PARAMETER)
                .is_some(),
            detaches,
            "{}",
            definition.name
        );
        offered += usize::from(detaches);
    }
    assert_eq!(
        offered,
        detachable.len(),
        "every detachable tool was checked"
    );
    for name in [
        "checklist_add",
        "checklist_edit",
        "checklist_read",
        "context_compact",
        "file_read",
        "memory_write",
        "scratchpad_read",
    ] {
        let tool = registry
            .get(name)
            .unwrap_or_else(|| panic!("{name} is registered"));
        let refused = super::admit_arguments(
            &*tool,
            &tool.definition(),
            &serde_json::json!({"background": true}),
            None,
        );
        assert!(refused.is_err(), "{name}: {refused:?}");
    }
}

/// A pathological argument costs one pass over itself, not one distance matrix per candidate,
/// which is what lets the lookup doors accept any name the column holds rather than capping
/// length.
///
/// Counted, not timed: a wall-clock bound measures the machine as much as the code, and a
/// flake on a loaded CI runner and a real regression look identical.
#[test]
fn a_pathological_name_does_not_run_a_distance_matrix_per_candidate() {
    let candidates: Vec<String> = (0..500).map(|index| format!("memory-{index}")).collect();
    let needle = "x".repeat(200_000);

    // Counted at the callee, not in the caller's iterator: every candidate is still visited
    // (the band is inside the loop), so counting visits answers identically whether or not the
    // band is there.
    EDIT_DISTANCE_CALLS.with(|calls| calls.set(0));
    let hint = did_you_mean_hint(&needle, candidates.iter().map(String::as_str));
    let built = EDIT_DISTANCE_CALLS.with(std::cell::Cell::get);

    assert!(
        hint.is_empty(),
        "nothing is within an edit of a 200,000-character name: {hint}"
    );
    assert_eq!(
        built,
        0,
        "no 11-character candidate is within an edit-distance threshold of a \
             200,000-character name, so none should have reached the matrix; {built} of {} did, \
             at ~200,000 x 11 cells each",
        candidates.len()
    );

    // The control, so "no matrices" is not passing because the function stopped working: a name
    // one edit away is still suggested, and that path *does* build the matrix.
    EDIT_DISTANCE_CALLS.with(|calls| calls.set(0));
    let near = did_you_mean_hint("memory-1", candidates.iter().map(String::as_str));
    assert!(
        near.contains("memory-1"),
        "a near miss must still be suggested: {near}"
    );
    assert!(
        EDIT_DISTANCE_CALLS.with(std::cell::Cell::get) > 0,
        "a needle inside the band must reach the matrix, or the band is refusing everything"
    );
}

use meka_base::config::BuiltinToolFilter;

use super::{testing::shared_permission_for_test, *};

pub(super) fn checklist_for_test() -> meka_base::checklist::SharedChecklist {
    meka_base::checklist::SharedChecklist::default()
}

/// Every built-in that takes a meaningful argument must be able to show one in the tool-call
/// indicator, and must still be able to when the tool's schema next changes.
///
/// Three failure modes: no rule at all (replayed history has no schema, so the built-in
/// replays bare from the log); no rule and no `required` (even the live line has nothing to
/// reach for); and a rule that has gone stale, because the map names a parameter by string and
/// renaming that parameter silently breaks it, which is why the probe is built from each
/// tool's declared properties rather than from a fixed list.
///
/// Every argument the omission table names is one the tool declares, so a renamed parameter
/// cannot leave the screen drawing an argument beside the diff that already shows it.
#[tokio::test]
async fn every_omitted_change_param_is_a_declared_parameter() {
    let registry = registry_with_every_builtin().await;
    let loaded: Vec<String> = MCP_META_TOOL_NAMES.iter().map(|n| n.to_string()).collect();
    let mut listed = 0;
    for definition in registry.definitions_active_with_loaded(&loaded) {
        let omitted = builtin_change_params(&definition.name);
        listed += usize::from(!omitted.is_empty());
        for key in omitted {
            assert!(
                definition.parameters["properties"].get(*key).is_some(),
                "{} omits `{key}` from its argument block, which it does not declare",
                definition.name
            );
        }
    }
    assert_eq!(
        listed, 6,
        "the two file tools, memory_write, memory_edit, skill_write and skill_edit"
    );
}

/// The sweep is over the whole registry rather than `BUILTIN_TOOL_NAMES` so that each name
/// arrives with its real schema, and it asserts at the end that it saw every name, because a
/// family missing from the registry would otherwise go unexamined.
#[tokio::test]
async fn every_tool_with_arguments_can_show_a_primary_param() {
    // Meka's own universal parameters. A tool whose schema is only these takes no argument of
    // its own and has nothing to display.
    const UNIVERSAL: &[&str] = &[SCRATCHPAD_PARAMETER, BACKGROUND_PARAMETER];

    let registry = registry_with_every_builtin().await;
    // The MCP meta-tools are registered deferred, which is what keeps them out of an ordinary
    // turn's tool list; naming them as loaded is how the sweep sees them.
    let loaded: Vec<String> = MCP_META_TOOL_NAMES.iter().map(|n| n.to_string()).collect();

    let mut swept: HashSet<String> = HashSet::new();
    for definition in registry.definitions_active_with_loaded(&loaded) {
        swept.insert(definition.name.clone());
        let own_properties = definition
            .parameters
            .get("properties")
            .and_then(|properties| properties.as_object())
            .map(|properties| {
                properties
                    .keys()
                    .filter(|key| !UNIVERSAL.contains(&key.as_str()))
                    .count()
            })
            .unwrap_or(0);
        assert_eq!(
            own_properties == 0,
            BUILTINS_WITHOUT_ARGUMENTS.contains(&definition.name.as_str()),
            "{} takes {} argument(s), so `BUILTINS_WITHOUT_ARGUMENTS` {} list it",
            definition.name,
            own_properties,
            if own_properties == 0 {
                "should"
            } else {
                "must not"
            },
        );
        if own_properties == 0 {
            continue;
        }
        assert!(
            primary_param_answers_for_schema(&definition.name, &definition.parameters),
            "{} takes arguments, but `builtin_primary_param` returns nothing for an input \
                 built from its own schema: either it has no rule, or its rule names a parameter \
                 the tool no longer declares. Its tool-call indicator renders with no argument, \
                 live and when replayed from the log.",
            definition.name,
        );
    }

    for name in BUILTIN_TOOL_NAMES {
        assert!(
            swept.contains(*name),
            "{name} was never examined: `registry_with_every_builtin` does not register it, so \
                 nothing above checked whether its indicator can show an argument",
        );
    }
}

/// Every built-in's schema converts to the `Schema` a `google-ai-subscription` request declares it
/// with: an object, holding at every depth only keys that message has a field for and types under
/// the names it gives them, with every property the tool declares still declared. And one the
/// endpoint takes, which rejects a whole request over one declaration it faults: `items` on an
/// array alone and on every array, `properties` and `required` on an object alone, every required
/// name a declared property and every property named, every `enum` a list of strings none of which
/// is empty, every size limit an int64.
///
/// The sweep is over the whole registry, and asserts it saw every name, for the reason
/// `every_tool_with_arguments_can_show_a_primary_param` gives.
#[tokio::test]
async fn every_builtin_schema_converts_to_a_gemini_schema() {
    /// The fields of Gemini's `Schema` message a converted schema may hold.
    const SCHEMA_FIELDS: &[&str] = &[
        "type",
        "description",
        "title",
        "format",
        "enum",
        "properties",
        "required",
        "items",
        "nullable",
        "anyOf",
        "minimum",
        "maximum",
        "pattern",
        "default",
        "example",
        "minItems",
        "maxItems",
        "minLength",
        "maxLength",
        "minProperties",
        "maxProperties",
    ];
    const TYPES: &[&str] = &[
        "OBJECT", "STRING", "INTEGER", "NUMBER", "BOOLEAN", "ARRAY", "NULL",
    ];

    fn assert_is_a_gemini_schema(tool: &str, path: &str, schema: &serde_json::Value) {
        let object = schema
            .as_object()
            .unwrap_or_else(|| panic!("{tool}: {path} is not an object: {schema}"));
        let kind = object.get("type").and_then(|kind| kind.as_str());
        assert_eq!(
            object.contains_key("items"),
            kind == Some("ARRAY"),
            "{tool}: {path} is {kind:?}, and only an array holds `items`, as every array does"
        );
        for key in ["properties", "required"] {
            assert!(
                !object.contains_key(key) || kind == Some("OBJECT"),
                "{tool}: {path} is {kind:?} and holds `{key}`, which only an object does"
            );
        }
        for name in object
            .get("required")
            .and_then(|required| required.as_array())
            .into_iter()
            .flatten()
        {
            let declared = name.as_str().is_some_and(|name| {
                object
                    .get("properties")
                    .is_some_and(|properties| properties.get(name).is_some())
            });
            assert!(
                declared,
                "{tool}: {path} requires {name}, which it does not declare"
            );
        }
        for (key, value) in object {
            assert!(
                SCHEMA_FIELDS.contains(&key.as_str()),
                "{tool}: {path} holds `{key}`, which the message has no field for"
            );
            match key.as_str() {
                "type" => assert!(
                    value.as_str().is_some_and(|name| TYPES.contains(&name)),
                    "{tool}: {path} names the type {value}"
                ),
                "properties" => {
                    for (name, property) in value.as_object().expect("properties") {
                        assert!(
                            !name.is_empty(),
                            "{tool}: {path} declares a nameless property"
                        );
                        assert_is_a_gemini_schema(tool, &format!("{path}.{name}"), property);
                    }
                }
                "items" => assert_is_a_gemini_schema(tool, &format!("{path}[]"), value),
                "anyOf" => {
                    for alternative in value.as_array().expect("alternatives") {
                        assert_is_a_gemini_schema(tool, &format!("{path}|"), alternative);
                    }
                }
                "enum" => assert!(
                    value.as_array().is_some_and(|values| values
                        .iter()
                        .all(|value| value.as_str().is_some_and(|value| !value.is_empty()))),
                    "{tool}: {path}.enum is {value}, not a list of strings that say something"
                ),
                "description" | "title" | "format" | "pattern" => assert!(
                    value.is_string(),
                    "{tool}: {path}.{key} is {value}, not a string"
                ),
                "minItems" | "maxItems" | "minLength" | "maxLength" | "minProperties"
                | "maxProperties" => assert!(
                    value
                        .as_str()
                        .is_some_and(|limit| limit.parse::<i64>().is_ok_and(|limit| limit >= 0)),
                    "{tool}: {path}.{key} is {value}, not an int64 as a string"
                ),
                _ => {}
            }
        }
    }

    let registry = registry_with_every_builtin().await;
    let loaded: Vec<String> = MCP_META_TOOL_NAMES.iter().map(|n| n.to_string()).collect();

    let mut swept: HashSet<String> = HashSet::new();
    for definition in registry.definitions_active_with_loaded(&loaded) {
        swept.insert(definition.name.clone());
        let converted = meka_provider::gemini_schema_for_test(&definition.parameters);
        assert_eq!(
            converted.get("type"),
            Some(&serde_json::json!("OBJECT")),
            "{}",
            definition.name
        );
        assert_is_a_gemini_schema(&definition.name, "parameters", &converted);
        // Nothing a call needs is lost on the way: every property the tool declares is still
        // declared.
        let declared = |schema: &serde_json::Value| {
            schema
                .get("properties")
                .and_then(|properties| properties.as_object())
                .map(|properties| properties.keys().cloned().collect::<Vec<_>>())
                .unwrap_or_default()
        };
        assert_eq!(
            declared(&converted),
            declared(&definition.parameters),
            "{}",
            definition.name
        );
    }

    for name in BUILTIN_TOOL_NAMES {
        assert!(
            swept.contains(*name),
            "{name} was never examined: `registry_with_every_builtin` does not register it"
        );
    }
}

/// A registry holding every name in [`BUILTIN_TOOL_NAMES`], for tests that must not silently
/// skip a family.
///
/// `build_default_for_test` alone is not enough: the skill authoring tools need `agent_managed`,
/// the `task_*` and `context_*` families are registered by their own hosts, and the MCP
/// meta-tools appear only once a server is configured. None of them need to *work* here, only
/// to answer `definition()`, so the collaborators are the cheapest that construct: an in-memory
/// store, a zeroed gauge, and a server whose command does not exist (`prepare` validates config
/// and spawns nothing).
/// Which built-ins report a failure as their output, so the `scratchpad` redirect takes it:
/// the shell alone, whose exit code and output are the result however the command ended.
#[tokio::test]
async fn only_the_shell_reports_a_failure_as_its_output() {
    let registry = registry_with_every_builtin().await;
    let reporting: Vec<String> = registry
        .registered_tool_names()
        .into_iter()
        .filter(|name| {
            registry
                .get(name)
                .is_some_and(|tool| tool.reports_failure_as_output())
        })
        .collect();
    assert_eq!(reporting, vec!["shell_execute".to_string()]);
}

/// Which built-ins keep their result inline, so the `scratchpad` redirect leaves it there:
/// the scratchpad's own tools, the checklist's and `context_replace`.
#[tokio::test]
async fn the_scratchpad_the_checklist_and_context_replace_keep_their_result_inline() {
    let registry = registry_with_every_builtin().await;
    let mut inline: Vec<String> = registry
        .registered_tool_names()
        .into_iter()
        .filter(|name| {
            registry
                .get(name)
                .is_some_and(|tool| tool.keeps_result_inline())
        })
        .collect();
    inline.sort();
    assert_eq!(inline, [
        "checklist_add",
        "checklist_edit",
        "checklist_read",
        "context_replace",
        "scratchpad_delete",
        "scratchpad_edit",
        "scratchpad_list",
        "scratchpad_load_file",
        "scratchpad_merge",
        "scratchpad_read",
        "scratchpad_rename",
        "scratchpad_save_file",
        "scratchpad_write",
    ]);
}

async fn registry_with_every_builtin() -> ToolRegistry {
    let registry = tool_registry_for_test_with(BuiltinToolFilter::default(), true).await;
    let store = Store::for_test().await;

    registry.enable_background();
    for tool in task_tools::build(
        store.clone(),
        crate::session::ToolSite::for_test(),
        Arc::new(task_tools::StoreTasks::new(
            store.clone(),
            crate::background::BackgroundTasks::default(),
        )),
    ) {
        registry.register(tool).expect("register task tool");
    }

    for definition in [
        subagent::agent_spawn_definition(&[]),
        subagent::agent_list_definition(),
        subagent::agent_followup_definition(),
        subagent::agent_steer_definition(),
        subagent::agent_delete_definition(),
    ] {
        registry
            .register(Arc::new(SchemaOnlyTool { definition }))
            .expect("register subagent schema");
    }

    let server = meka_base::config::McpServerConfig {
        name: "fixture-srv".to_string(),
        transport: meka_base::config::McpTransport::Stdio,
        command: Some("/bin/false".to_string()),
        args: None,
        env: None,
        url: None,
        headers: None,
        headers_helper: None,
        auth: None,
        permission: None,
        allowed_tools: None,
        disabled_tools: None,
        eager_load_tools: None,
        deferral: None,
        tool_permissions: None,
        trust_read_only_hint: None,
        disabled: None,
        required: None,
    };
    let manager = meka_mcp::McpClientManager::prepare(
        &[server],
        None,
        None,
        meka_mcp::McpClientContext::new(),
        meka_base::config::DEFAULT_MCP_TOOL_TIMEOUT,
    )
    .await
    .expect("prepare with one configured server");
    mcp_resources::register_all(&registry, manager);

    registry
}

/// Stands in for a tool whose only interesting part here is its schema.
///
/// The `agent_*` family's real tools carry a `ToolBuilderParams` that reaches most of the
/// process; their schemas are free-standing functions precisely so a caller can have the
/// declaration without the machinery, and this is such a caller.
struct SchemaOnlyTool {
    definition: ToolDefinition,
}

#[async_trait]
impl Tool for SchemaOnlyTool {
    fn definition(&self) -> ToolDefinition {
        self.definition.clone()
    }

    fn required_permission(&self) -> Permission {
        Permission::Read
    }

    /// An error rather than a panic, so a later test that reaches
    /// [`registry_with_every_builtin`] for some other reason and dispatches one of these fails
    /// on its own assertion instead of on this one's stack.
    async fn execute(
        &self,
        _input: serde_json::Value,
        _context: crate::ToolContext,
    ) -> Result<ToolOutput> {
        Err(meka_base::error::MekaError::ToolExecution {
            tool_name: self.definition.name.clone(),
            message: "registered for its schema only and cannot run".to_string(),
        })
    }
}

pub(super) async fn tool_registry_for_test() -> ToolRegistry {
    tool_registry_for_test_with_filter(BuiltinToolFilter::default()).await
}

pub(super) async fn tool_registry_for_test_with_filter(filter: BuiltinToolFilter) -> ToolRegistry {
    tool_registry_for_test_with(filter, false).await
}

pub(super) async fn tool_registry_for_test_with(
    filter: BuiltinToolFilter,
    skills_managed: bool,
) -> ToolRegistry {
    let store = Store::for_test().await;
    let shared_session_id = crate::session::SharedSessionId::default();
    let sandbox_capability = meka_base::sandbox::detect();
    let backend_probe = meka_base::sandbox::BackendProbe::Ok(sandbox_capability.clone());
    ToolRegistry::build_default_for_test(
        &crate::session::SessionMaterials {
            providers: std::sync::Arc::new(meka_provider::ProviderRegistry::for_test(
                store.token_store(),
                &["test-profile"],
            )),
            core: crate::session::CoreMaterials {
                web_client: meka_base::config::WebClientConfig::default(),
                sandbox_enabled: true,
                sandbox_capability,
                sandbox_backend: meka_base::config::SandboxBackend::Landlock,
                backend_probe,
                builtin_filter: filter,
                write_locks: meka_base::workspace::WriteLocks::default(),
                running_subagents: Default::default(),
                directories: meka_base::paths::Directories::new(None, None),
            },
            skills: meka_base::skills::SkillCache::for_root(None),
            skills_agent_managed: skills_managed,
            memories: meka_store::memory::MemoryStore::detached(),
            schedule: meka_base::config::ResolvedScheduleConfig::default(),
            background: meka_base::config::ResolvedBackgroundConfig::default(),
            ..crate::session::SessionMaterials::for_test(store)
        },
        &crate::session::SessionCells {
            session_id: shared_session_id,
            project: Default::default(),
            checklist: checklist_for_test(),
            background_tasks: crate::background::BackgroundTasks::default(),
            ..crate::session::SessionCells::for_test(
                shared_permission_for_test(),
                meka_base::workspace::cwd_for_test(),
                meka_base::workspace::roots_for_test(),
            )
        },
        &crate::session::AgentOptions::for_test(),
        crate::subagent::no_children_for_test(),
    )
    .expect("default web client config should build cleanly")
}

/// The `send_file` schema, as mekabridge advertises it.
fn send_file_schema() -> serde_json::Value {
    serde_json::json!({
        "type": "object",
        "properties": {
            "conversation": {"type": "string", "description": "Target conversation"},
            "path": {"type": "string", "description": "Path to the file"},
            "caption": {"type": ["string", "null"], "description": "Optional caption"},
            "as_photo": {
                "type": "boolean",
                "default": false,
                "description": "Send as a viewable photo rather than a downloadable document.",
            },
        },
        "required": ["conversation", "path"]
    })
}

/// A call that succeeds, takes a silently wrong default, and has to be told about the flag
/// that would have fixed it.
#[test]
fn schema_disagreement_names_the_unused_parameter() {
    let input = serde_json::json!({"conversation": "telegram:1", "path": "/tmp/a.png"});
    let advisory = schema_disagreement(
        "mcp__mekabridge__send_file",
        &input,
        &send_file_schema(),
        true,
    )
    .expect("blind call omitting as_photo must be advised");

    assert!(
        advisory.contains("as_photo (boolean, default false)"),
        "{advisory}"
    );
    assert!(advisory.contains("viewable photo"), "{advisory}");
    assert!(advisory.contains("caption"), "{advisory}");
    assert!(advisory.contains("tool_load"), "{advisory}");
    // Parameters the call did supply are not worth repeating back.
    assert!(!advisory.contains("\n  path ("), "{advisory}");
}

/// The same call, once the model has actually seen the schema, is not worth a word.
#[test]
fn schema_disagreement_is_silent_for_a_loaded_tool() {
    let input = serde_json::json!({"conversation": "telegram:1", "path": "/tmp/a.png"});
    assert!(
        schema_disagreement(
            "mcp__mekabridge__send_file",
            &input,
            &send_file_schema(),
            false
        )
        .is_none()
    );
}

/// What a server binary older than its own source looks like from the caller's side.
#[test]
fn schema_disagreement_flags_an_undeclared_argument() {
    let schema = serde_json::json!({
        "type": "object",
        "properties": {"path": {"type": "string", "description": "Path"}},
    });
    let input = serde_json::json!({"path": "/tmp/a.png", "as_photo": true});
    let advisory = schema_disagreement("send_file", &input, &schema, false).expect("advised");

    assert!(
        advisory.contains("not declared in this tool's schema"),
        "{advisory}"
    );
    assert!(advisory.contains("as_photo"), "{advisory}");
    // Nothing to load: this tool's schema is already in hand.
    assert!(!advisory.contains("tool_load"), "{advisory}");
}

/// `scratchpad` works on every tool and is consumed by the agent loop, so an MCP schema that
/// doesn't mention it is not a disagreement.
#[test]
fn schema_disagreement_ignores_the_scratchpad_parameter() {
    let schema = serde_json::json!({
        "type": "object",
        "properties": {"path": {"type": "string", "description": "Path"}},
    });
    let input = serde_json::json!({"path": "/tmp/a.png", "scratchpad": "out"});
    assert!(schema_disagreement("mcp__x__read", &input, &schema, false).is_none());
}

#[test]
fn schema_disagreement_respects_additional_properties() {
    let schema = serde_json::json!({
        "type": "object",
        "properties": {"path": {"type": "string", "description": "Path"}},
        "additionalProperties": true,
    });
    let input = serde_json::json!({"path": "/tmp/a.png", "extra": 1});
    assert!(schema_disagreement("open", &input, &schema, false).is_none());
}

#[test]
fn schema_disagreement_ignores_schemas_with_nothing_to_say() {
    let input = serde_json::json!({"anything": 1});
    assert!(schema_disagreement("x", &input, &serde_json::json!({}), true).is_none());
    assert!(
        schema_disagreement(
            "x",
            &input,
            &serde_json::json!({"type": "object", "properties": {}}),
            true
        )
        .is_none()
    );
}

#[test]
fn schema_disagreement_caps_the_list() {
    let mut properties = serde_json::Map::new();
    for index in 0..MAX_ADVISED_PARAMETERS + 3 {
        properties.insert(
            format!("option_{index}"),
            serde_json::json!({"type": "string", "description": "An option"}),
        );
    }
    let schema = serde_json::json!({"type": "object", "properties": properties});
    let advisory = schema_disagreement("x", &serde_json::json!({}), &schema, true).expect("some");
    assert!(advisory.contains("(+3 more)"), "{advisory}");
}

/// Undocumented parameters are skipped: naming a knob without saying what it does is not enough
/// to act on, and the schema is one `tool_load` away.
#[test]
fn schema_disagreement_skips_undocumented_parameters() {
    let schema = serde_json::json!({
        "type": "object",
        "properties": {
            "path": {"type": "string", "description": "Path"},
            "mystery": {"type": "string"},
        },
    });
    assert!(schema_disagreement("x", &serde_json::json!({"path": "/a"}), &schema, true).is_none());
}

/// A server that already advertises `background` owns the name. Silently redefining it would be
/// a far worse bug than losing the feature on that one tool.
#[test]
fn offer_background_never_shadows_a_real_parameter() {
    let mut schema = serde_json::json!({
        "type": "object",
        "properties": {
            "background": {"type": "string", "description": "Wallpaper to set"}
        }
    });
    offer_background(&mut schema);
    assert_eq!(
        schema["properties"]["background"]["type"],
        serde_json::json!("string")
    );
}

#[test]
fn offer_background_leaves_a_no_argument_schema_alone() {
    let mut schema = serde_json::json!({"type": "object"});
    offer_background(&mut schema);
    assert!(schema.get("properties").is_none());
}

/// A schema for a tool that declares neither of Meka's parameters, which is the ordinary case
/// and the one where Meka owns both names.
fn plain_schema() -> serde_json::Value {
    serde_json::json!({
        "type": "object",
        "properties": {"command": {"type": "string"}}
    })
}

/// The flag is Meka's, so it must never reach the tool, least of all a remote MCP server that
/// never advertised the key.
#[test]
fn take_background_flag_removes_it_from_the_arguments() {
    let schema = plain_schema();
    let (input, detach) = take_background_flag(
        &serde_json::json!({"command": "make", "background": true}),
        &schema,
    );
    assert!(detach);
    assert_eq!(input, serde_json::json!({"command": "make"}));

    let (input, detach) = take_background_flag(
        &serde_json::json!({"command": "make", "background": false}),
        &schema,
    );
    assert!(!detach);
    assert_eq!(input, serde_json::json!({"command": "make"}));

    let (input, detach) = take_background_flag(&serde_json::json!({"command": "make"}), &schema);
    assert!(!detach);
    assert_eq!(input, serde_json::json!({"command": "make"}));
}

#[test]
fn take_background_flag_treats_a_non_boolean_as_absent() {
    for value in [
        serde_json::json!("yes"),
        serde_json::json!(1),
        serde_json::json!(null),
    ] {
        let (input, detach) =
            take_background_flag(&serde_json::json!({"background": value}), &plain_schema());
        assert!(!detach, "a wrong-typed flag must not detach by accident");
        assert_eq!(input, serde_json::json!({}));
    }
}

/// A tool that advertises `background` itself owns the name: `offer_background` declines to
/// shadow it, so the model is looking at the *tool's* parameter and the argument is the tool's
/// to receive. An image tool taking `background: "transparent"`, or an exec server with a
/// detach flag of its own, would otherwise have the argument eaten before dispatch.
#[test]
fn a_tool_that_declares_background_keeps_its_own_argument() {
    let owned = serde_json::json!({
        "type": "object",
        "properties": {
            "prompt": {"type": "string"},
            "background": {"type": "string", "description": "Backdrop color"}
        }
    });

    // Not spliced, so the model never saw Meka's version.
    let mut offered = owned.clone();
    offer_background(&mut offered);
    assert_eq!(offered, owned, "Meka must not shadow the tool's parameter");

    // Not stripped, not detached, and not refused for being the wrong type for a flag it is
    // not.
    let call = serde_json::json!({"prompt": "a cat", "background": "transparent"});
    let (input, detach) = take_background_flag(&call, &owned);
    assert!(!detach, "the tool's parameter is not a detach request");
    assert_eq!(
        input, call,
        "the tool must receive the argument it declared"
    );
    assert_eq!(meka_parameter_error(&call, &owned), None);
}

/// The same question for `scratchpad`, which needs a weaker test: Meka's own builtins declare
/// it, as a string, so presence proves nothing and only a conflicting *type* means the tool
/// has its own idea of the name.
#[test]
fn scratchpad_ownership_turns_on_the_declared_type() {
    let builtin_style = serde_json::json!({
        "type": "object",
        "properties": {"scratchpad": {"type": "string"}}
    });
    let complaint = meka_parameter_error(&serde_json::json!({"scratchpad": 7}), &builtin_style);
    assert!(
        complaint.is_some(),
        "a tool declaring it as a string agrees with Meka, so the check still applies",
    );

    let someone_elses = serde_json::json!({
        "type": "object",
        "properties": {"scratchpad": {"type": "integer"}}
    });
    assert_eq!(
        meka_parameter_error(&serde_json::json!({"scratchpad": 7}), &someone_elses),
        None,
        "a tool that means a number by the name is entitled to be sent one",
    );
}

/// Some models emit every argument as a string whatever the schema says; GLM does it through
/// OpenRouter. Both of Meka's own parameters decide what a call does rather than what it is
/// called with, so the answer is to say so and let the model retry, not to read the wrong type
/// as absent (a silent no-op) or to guess at it (a contract where `"true"` works and `"yes"`
/// does not).
#[test]
fn a_wrong_typed_meka_parameter_is_refused_by_name() {
    for value in [
        serde_json::json!("true"),
        serde_json::json!("yes"),
        serde_json::json!(1),
    ] {
        let complaint =
            meka_parameter_error(&serde_json::json!({"background": value}), &plain_schema())
                .expect("a wrong-typed background flag must be refused, not silently ignored");
        assert!(complaint.contains("background"), "{complaint}");
        assert!(complaint.contains("boolean"), "{complaint}");
    }

    assert_eq!(
        meka_parameter_error(&serde_json::json!({"background": "yes"}), &plain_schema()),
        Some(
            "`background` must be a boolean (`true` or `false`, unquoted), but this \
                 call sent a string. Send that, or leave `background` out."
                .to_string()
        ),
        "it says what to send once"
    );
    assert_eq!(
        meka_parameter_error(&serde_json::json!({"scratchpad": 7}), &plain_schema()),
        Some(
            "`scratchpad` must be a string naming the entry to save under, but this \
                 call sent a number. Send that, or leave `scratchpad` out."
                .to_string()
        ),
        "a wrong-typed scratchpad name must be refused"
    );
}

/// Models emit `null` for optional arguments they are not using, and a tool's own arguments
/// belong to the tool: refusing either would cost capability without catching a bug.
#[test]
fn well_formed_and_absent_parameters_pass() {
    for input in [
        serde_json::json!({"command": "make", "background": true}),
        serde_json::json!({"command": "make", "background": false}),
        serde_json::json!({"command": "make", "background": null}),
        serde_json::json!({"command": "make", "scratchpad": "build-log"}),
        serde_json::json!({"command": "make", "scratchpad": null}),
        serde_json::json!({"command": "make"}),
        // The tool's own arguments, wrong-typed on purpose: not Meka's to police.
        serde_json::json!({"command": 12, "timeout": "30"}),
        serde_json::json!("not an object at all"),
    ] {
        assert_eq!(
            meka_parameter_error(&input, &plain_schema()),
            None,
            "{input}"
        );
    }
}

/// `background` is spliced into the definitions sent to the provider, not into the raw one this
/// check reads, so without an exemption it would be reported as an undeclared argument.
#[test]
fn schema_disagreement_ignores_the_background_parameter() {
    let schema = serde_json::json!({
        "type": "object",
        "properties": {"command": {"type": "string", "description": "Shell command"}},
    });
    let input = serde_json::json!({"command": "make", "background": true});
    assert!(schema_disagreement("shell_execute", &input, &schema, false).is_none());
}

/// The commonest slip: naming the tool without its `mcp__<server>__` prefix. Edit distance
/// alone puts the answer seventeen operations away, so the segment match has to carry it.
fn decide(required: Permission, level: Permission, approvals: bool) -> &'static str {
    match admit_tool_call("t", required, level, approvals, false) {
        Admission::Run => "run",
        Admission::Ask => "ask",
        Admission::Refuse(_) => "refuse",
    }
}

/// The one rule, at every level: within the level runs, above it is refused, and the switch
/// turns that refusal into a question. Nothing sits above `unrestricted`, so it never asks.
#[test]
fn a_call_above_the_level_is_refused_or_asked_and_never_run() {
    assert_eq!(
        decide(Permission::Workspace, Permission::Read, false),
        "refuse"
    );
    assert_eq!(decide(Permission::Workspace, Permission::Read, true), "ask");
    assert_eq!(decide(Permission::Read, Permission::Read, true), "run");
    assert_eq!(decide(Permission::Read, Permission::None, true), "ask");
    assert_eq!(decide(Permission::Read, Permission::None, false), "refuse");
    assert_eq!(
        decide(Permission::Unrestricted, Permission::Unrestricted, true),
        "run"
    );
    // `workspace` runs a tool that requires `unrestricted` when Meka can confine it; the
    // approval question is never asked for a call the level already covers.
    assert_eq!(
        decide(Permission::Unrestricted, Permission::Workspace, true),
        "run"
    );
}

/// A tool Meka cannot confine is the one case where `workspace` covers the requirement and
/// still cannot deliver it: refused, or asked about when the switch is on.
#[test]
fn an_unconfinable_call_at_workspace_is_asked_about_when_approvals_are_on() {
    let refused = admit_tool_call(
        "mcp__x__t",
        Permission::Unrestricted,
        Permission::Workspace,
        false,
        true,
    );
    assert!(matches!(refused, Admission::Refuse(_)));
    let asked = admit_tool_call(
        "mcp__x__t",
        Permission::Unrestricted,
        Permission::Workspace,
        true,
        true,
    );
    assert!(matches!(asked, Admission::Ask));
    // Not at `unrestricted`, which promises no boundary to fail to apply.
    let run = admit_tool_call(
        "mcp__x__t",
        Permission::Unrestricted,
        Permission::Unrestricted,
        true,
        true,
    );
    assert!(matches!(run, Admission::Run));
}

/// The refusal names the level it would take, which is what the model relays to the user.
#[test]
fn a_refusal_names_the_required_level() {
    let Admission::Refuse(output) = admit_tool_call(
        "file_write",
        Permission::Workspace,
        Permission::Read,
        false,
        false,
    ) else {
        panic!("a call above the level with approvals off is refused");
    };
    let text = output.text_content();
    assert!(output.is_error);
    assert!(
        text.starts_with("Tool error: 'file_write' requires `workspace`"),
        "a refusal at the level is Meka's verdict on the call, under the failure label: {text}"
    );
    assert!(text.contains("the session is at `read`"), "{text}");
    // Meka's own decision is a refusal; "denied" is the user's answer at the prompt.
    assert!(!text.contains("denied"), "{text}");
}

/// The model has just called the tool, so its own failure reads as the message under the one
/// label, not as a log line that names the tool and the error's kind again.
#[test]
fn a_tool_s_own_failure_reads_as_its_message_alone() {
    let output = ToolOutput::from_error(&meka_base::error::MekaError::ToolExecution {
        tool_name: "file_read".to_string(),
        message: "missing or blank 'path' parameter".to_string(),
    });
    assert!(output.is_error);
    assert_eq!(
        output.text_content(),
        "Tool error: missing or blank 'path' parameter"
    );
}

/// An MCP tool's failure names the server once, the way a person names it in the config, and
/// leaves the tool out, since the model has just called it.
#[test]
fn an_mcp_tool_s_failure_names_its_server_once() {
    let output = ToolOutput::from_error(&meka_base::error::MekaError::McpToolExecution {
        server_name: "exa".to_string(),
        tool_name: "web_search_exa".to_string(),
        message: "rate limited".to_string(),
    });
    assert!(output.is_error);
    assert_eq!(
        output.text_content(),
        "Tool error: MCP server 'exa': rate limited"
    );
}

/// Every other failure is not the tool's own, so its kind is news to the model and stays.
#[test]
fn any_other_failure_reads_as_its_display_under_the_label() {
    let output = ToolOutput::from_error(&meka_base::error::MekaError::Database(
        "disk I/O error".to_string(),
    ));
    assert!(output.is_error);
    assert_eq!(
        output.text_content(),
        "Tool error: database error: disk I/O error"
    );
}

/// A failure a tool states itself and one it returns as an error read under one label, with the
/// message after it as the tool wrote it: on a wire with no error flag on a tool result the label
/// is the only mark of a failure, and a second spelling would be a second word for one thing.
#[tokio::test]
async fn a_failure_a_tool_states_and_an_error_it_returns_read_under_one_label() {
    let registry = tool_registry_for_test().await;
    let tool = registry
        .get("image_render")
        .expect("image_render is registered");
    let context = || super::ToolContext::for_test(tokio_util::sync::CancellationToken::new());

    let stated = tool
        .execute(
            serde_json::json!({"from_scratchpad": "shot", "base64": "AAAA"}),
            context(),
        )
        .await
        .expect("both inputs at once is a failure the tool states");
    let returned = match tool.execute(serde_json::json!({}), context()).await {
        Err(error) => ToolOutput::from_error(&error),
        Ok(output) => panic!("no input is an error the tool returns: {output:?}"),
    };

    assert!(stated.is_error && returned.is_error);
    assert_eq!(
        stated.text_content(),
        "Tool error: provide exactly one of `from_scratchpad` or `base64`, not both."
    );
    assert_eq!(
        returned.text_content(),
        "Tool error: missing `from_scratchpad` or `base64` parameter"
    );
}

#[test]
fn did_you_mean_matches_on_the_final_segment() {
    let registered = ["mcp__mekabridge__send_file", "file_read"];
    let hint = did_you_mean_hint("send_file", registered.into_iter());
    assert_eq!(hint, " Did you mean `mcp__mekabridge__send_file`?");
}

#[test]
fn did_you_mean_catches_a_typo() {
    let registered = ["file_read", "file_write"];
    let hint = did_you_mean_hint("flie_read", registered.into_iter());
    assert_eq!(hint, " Did you mean `file_read`?");
}

/// A name typed with its words in another order is a near miss the distance cannot see: the
/// words are all there, and a config list or a resumed session holding the other order would
/// otherwise get a bare "matches nothing" with no direction.
#[test]
fn did_you_mean_catches_reordered_words() {
    let registered = ["beta_alpha", "beta_gamma", "file_read"];
    let hint = did_you_mean_hint("alpha_beta", registered.into_iter());
    assert_eq!(hint, " Did you mean `beta_alpha`?");
}

/// A bare noun that is a family prefix (`skill` for `skill_read`), and the reason the prefix
/// rule exists.
///
/// Distance alone cannot find this: the threshold scales with the *typed* name, so a
/// five-character needle allows one edit while every answer is five away. Without the rule a
/// resumed session reaching for the bare name gets a bare unknown-tool error and no direction.
#[test]
fn did_you_mean_points_a_bare_noun_at_its_family() {
    let registered = ["skill_read", "skill_write", "file_read"];
    let hint = did_you_mean_hint("skill", registered.into_iter());
    assert!(hint.contains("`skill_read`"), "{hint}");
    assert!(hint.contains("`skill_write`"), "{hint}");
    assert!(!hint.contains("file_read"), "{hint}");
    // A bare noun that is a family of three shows the whole family.
    let registered = ["gamma_edit", "gamma_read", "gamma_write", "file_read"];
    let hint = did_you_mean_hint("gamma", registered.into_iter());
    for member in ["gamma_edit", "gamma_read", "gamma_write"] {
        assert!(hint.contains(member), "{hint}");
    }
}

/// A whole family can exceed `MAX_SUGGESTIONS`, so which members survive truncation matters.
/// Alphabetically `skill_delete` leads and `skill_write` is cut, which points a retrying model
/// at the destructive verb first. The full four-tool set is the case the smaller fixture above
/// cannot show.
#[test]
fn did_you_mean_never_leads_with_the_destructive_family_member() {
    let registered = [
        "skill_delete",
        "skill_read",
        "skill_search",
        "skill_write",
        "file_read",
    ];
    let hint = did_you_mean_hint("skill", registered.into_iter());
    let delete = hint.find("skill_delete");
    let read = hint.find("skill_read").expect("read must be suggested");
    assert!(
        delete.is_none_or(|delete| delete > read),
        "the delete tool must never come first: {hint}"
    );
    assert!(hint.contains("`skill_write`"), "{hint}");
}

/// The prefix has to be a *name segment*, not any shared start, or `file_search` would
/// answer for `search` alongside genuinely-related tools and `scratchpad_read` would answer
/// for `scratch`.
#[test]
fn did_you_mean_prefix_rule_requires_an_underscore_boundary() {
    let registered = ["skillet_read"];
    assert_eq!(did_you_mean_hint("skill", registered.into_iter()), "");
}

#[test]
fn did_you_mean_is_silent_when_nothing_is_close() {
    let registered = ["file_read", "run_shell"];
    assert_eq!(
        did_you_mean_hint("frobnicate_widget", registered.into_iter()),
        ""
    );
}

#[test]
fn did_you_mean_lists_every_server_offering_the_segment() {
    let registered = ["mcp__a__send_file", "mcp__b__send_file"];
    let hint = did_you_mean_hint("send_file", registered.into_iter());
    assert_eq!(
        hint,
        " Did you mean `mcp__a__send_file` or `mcp__b__send_file`?"
    );
}

#[tokio::test]
async fn the_test_registry_holds_every_core_tool() {
    let registry = tool_registry_for_test().await;
    assert!(registry.get("file_read").is_some());
    assert!(registry.get("file_write").is_some());
    assert!(registry.get("file_edit").is_some());
    assert!(registry.get("file_find").is_some());
    assert!(registry.get("file_search").is_some());
    assert!(registry.get("shell_execute").is_some());
    assert!(registry.get("web_fetch").is_some());
    assert!(registry.get("checklist_add").is_some());
    assert!(registry.get("scratchpad_write").is_some());
    assert!(registry.get("scratchpad_read").is_some());
    assert!(registry.get("scratchpad_edit").is_some());
    assert!(registry.get("scratchpad_list").is_some());
    assert!(registry.get("scratchpad_delete").is_some());
    assert!(registry.get("skill_read").is_some());
    assert!(registry.get("memory_write").is_some());
    assert!(registry.get("memory_read").is_some());
    assert!(registry.get("memory_search").is_some());
    assert!(registry.get("memory_delete").is_some());
    assert!(registry.get("image_render").is_some());
    assert!(registry.get("tool_load").is_some());
    assert!(registry.get("nonexistent").is_none());
}

/// A store with no root is an *empty* store, not a disabled one: its tools still register, so
/// the agent can write the first memory into a directory that doesn't exist yet. Conflating
/// the two would make `meka tool list` hide tools a real session has.
#[tokio::test]
async fn empty_store_still_registers_its_tools() {
    let registry = tool_registry_for_test().await;
    assert!(registry.get("skill_read").is_some());
    assert!(registry.get("memory_write").is_some());
}

/// Reading skills is always on; authoring them is opt-in per installation. Two independent
/// gates, so a default session never sees a tool that rewrites the user's skill store.
#[tokio::test]
async fn skill_authoring_is_off_by_default_and_on_with_agent_managed() {
    let registry = tool_registry_for_test().await;
    assert!(registry.get("skill_read").is_some());
    assert!(registry.get("skill_search").is_some());
    assert!(
        registry.get("skill_write").is_none(),
        "skill_write must not register without [skills] agent_managed"
    );
    assert!(registry.get("skill_edit").is_none());
    assert!(registry.get("skill_delete").is_none());

    let registry = tool_registry_for_test_with(BuiltinToolFilter::default(), true).await;
    assert!(registry.get("skill_write").is_some());
    assert!(registry.get("skill_edit").is_some());
    assert!(registry.get("skill_delete").is_some());
}

/// The bare `skill` case, against the real registry rather than a hand-made list:
/// a resumed session whose history contains a `skill` call must be pointed somewhere useful,
/// and that only holds if the family really is registered under those names.
#[tokio::test]
async fn a_bare_skill_call_is_pointed_at_the_family_s_tools() {
    let registry = tool_registry_for_test().await;
    let registered = registry.registered_tool_names();
    let hint = did_you_mean_hint("skill", registered.iter().map(String::as_str));
    assert!(
        hint.contains("`skill_read`"),
        "the bare name must lead somewhere, got: {hint:?}"
    );
}

/// Checkpoints must offer calls that dispatch can submit for approval.
#[tokio::test]
async fn checkpoints_offer_tools_that_can_be_approved() {
    let registry = tool_registry_for_test_with(
        BuiltinToolFilter::from_config(
            None,
            Vec::new(),
            [("file_read".to_string(), Permission::Unrestricted)]
                .into_iter()
                .collect(),
        ),
        false,
    )
    .await;
    let listed = registry.checkpoint_tools(Permission::Read, true);
    assert!(listed.iter().any(|t| t.definition().name == "file_read"));
    let hidden = registry.checkpoint_tools(Permission::Read, false);
    assert!(!hidden.iter().any(|t| t.definition().name == "file_read"));
}

#[tokio::test]
async fn register_duplicate_returns_error() {
    struct DummyTool;
    #[async_trait::async_trait]
    impl Tool for DummyTool {
        fn definition(&self) -> ToolDefinition {
            ToolDefinition::new(
                "dup_tool".to_string(),
                "dummy".to_string(),
                serde_json::json!({}),
            )
        }

        fn required_permission(&self) -> Permission {
            Permission::Read
        }

        async fn execute(
            &self,
            _input: serde_json::Value,
            _context: crate::ToolContext,
        ) -> meka_base::error::Result<ToolOutput> {
            Ok(ToolOutput::text(String::new(), false))
        }
    }

    let registry = ToolRegistry::new();
    registry
        .register(Arc::new(DummyTool) as Arc<dyn Tool>)
        .expect("first registration succeeds");
    let error = registry
        .register(Arc::new(DummyTool) as Arc<dyn Tool>)
        .expect_err("second registration with same name must fail");
    let message = format!("{error}");
    assert!(
        message.contains("dup_tool"),
        "error message should mention the duplicate name, got: {message}"
    );
}

#[tokio::test]
async fn registry_filter_drops_disabled_tools() {
    let filter = BuiltinToolFilter::from_config(
        None,
        vec!["image_render".to_string(), "web_fetch".to_string()],
        HashMap::new(),
    );
    let registry = tool_registry_for_test_with_filter(filter).await;
    assert!(registry.get("file_read").is_some());
    assert!(registry.get("file_write").is_some());
    assert!(
        registry.get("image_render").is_none(),
        "image_render should be filtered out"
    );
    assert!(
        registry.get("web_fetch").is_none(),
        "web_fetch should be filtered out"
    );
}

#[tokio::test]
async fn registry_filter_allow_list_keeps_only_listed() {
    let filter = BuiltinToolFilter::from_config(
        Some(vec!["file_read".to_string(), "file_find".to_string()]),
        Vec::new(),
        HashMap::new(),
    );
    let registry = tool_registry_for_test_with_filter(filter).await;
    assert!(registry.get("file_read").is_some());
    assert!(registry.get("file_find").is_some());
    assert!(registry.get("file_write").is_none());
    assert!(registry.get("shell_execute").is_none());
    assert!(registry.get("web_fetch").is_none());
}

/// Stub tool that sleeps for a known duration before returning a payload derived from its
/// input. Observes the cancellation token via `select!` so cancellation tests can assert early
/// exit. Used to verify the parent and sub-agent dispatch loops actually run their `join_all`
/// futures in parallel and propagate cancellation correctly.
struct SleepTool {
    name: String,
    delay: std::time::Duration,
}

#[async_trait]
impl Tool for SleepTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: self.name.clone(),
            description: "test sleep tool".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "label": { "type": "string" }
                }
            }),
            ..Default::default()
        }
    }

    fn required_permission(&self) -> Permission {
        Permission::Read
    }

    async fn execute(
        &self,
        input: serde_json::Value,
        context: crate::ToolContext,
    ) -> Result<ToolOutput> {
        let cancellation = context.cancellation.clone();
        let label = input
            .get("label")
            .and_then(|v| v.as_str())
            .unwrap_or("default")
            .to_string();
        tokio::select! {
            _ = tokio::time::sleep(self.delay) => {
                Ok(ToolOutput::text(format!("done:{label}"), false))
            }
            _ = cancellation.cancelled() => {
                Ok(ToolOutput::text(format!("canceled:{label}"), true))
            }
        }
    }
}

/// Two tools each sleep ~200 ms; the total wall-clock must be much less than the sum, or
/// dispatch has become sequential.
#[tokio::test]
async fn parallel_dispatch_runs_tools_concurrently() {
    let registry = ToolRegistry::new_with_filter(BuiltinToolFilter::default());
    registry
        .register(Arc::new(SleepTool {
            name: "sleep_one".to_string(),
            delay: std::time::Duration::from_millis(200),
        }))
        .expect("registration should succeed");
    registry
        .register(Arc::new(SleepTool {
            name: "sleep_two".to_string(),
            delay: std::time::Duration::from_millis(200),
        }))
        .expect("registration should succeed");

    let tools = [
        ("a", "sleep_one", serde_json::json!({ "label": "first" })),
        ("b", "sleep_two", serde_json::json!({ "label": "second" })),
    ];
    let cancellation = CancellationToken::new();

    let start = std::time::Instant::now();
    let futures = tools.iter().map(|(_, name, input)| {
        let tool = registry.get(name).expect("tool registered above");
        let cancellation = cancellation.clone();
        async move {
            tool.execute(input.clone(), crate::ToolContext::for_test(cancellation))
                .await
        }
    });
    let outputs: Vec<_> = futures::future::join_all(futures).await;
    let elapsed = start.elapsed();

    // 500ms gives ~300ms headroom over the parallel ~200ms baseline while still being well
    // below the ~400ms serial-dispatch case. The wide margin absorbs scheduler jitter on slow
    // CI runners without losing the parallel-vs-sequential discrimination.
    assert!(
        elapsed < std::time::Duration::from_millis(500),
        "expected parallel execution (<500ms), got {elapsed:?}"
    );
    assert_eq!(outputs.len(), 2);
    let first = outputs[0].as_ref().expect("first should succeed");
    let second = outputs[1].as_ref().expect("second should succeed");
    assert_eq!(first.text_content(), "done:first");
    assert_eq!(second.text_content(), "done:second");
}

/// Verifies that the cancellation token threads through `tool.execute(...)` calls when many are
/// in flight. Canceling mid-batch should cause every running tool to observe the cancellation
/// and return early.
#[tokio::test]
async fn parallel_dispatch_respects_cancellation() {
    let registry = ToolRegistry::new_with_filter(BuiltinToolFilter::default());
    registry
        .register(Arc::new(SleepTool {
            name: "long_one".to_string(),
            delay: std::time::Duration::from_secs(10),
        }))
        .expect("registration should succeed");
    registry
        .register(Arc::new(SleepTool {
            name: "long_two".to_string(),
            delay: std::time::Duration::from_secs(10),
        }))
        .expect("registration should succeed");

    let tools = [
        ("a", "long_one", serde_json::json!({ "label": "first" })),
        ("b", "long_two", serde_json::json!({ "label": "second" })),
    ];
    let cancellation = CancellationToken::new();

    let cancel_handle = {
        let cancellation = cancellation.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            cancellation.cancel();
        })
    };

    let start = std::time::Instant::now();
    let futures = tools.iter().map(|(_, name, input)| {
        let tool = registry.get(name).expect("tool registered above");
        let cancellation = cancellation.clone();
        async move {
            tool.execute(input.clone(), crate::ToolContext::for_test(cancellation))
                .await
        }
    });
    let outputs: Vec<_> = futures::future::join_all(futures).await;
    let elapsed = start.elapsed();
    cancel_handle.await.expect("cancel task should not panic");

    assert!(
        elapsed < std::time::Duration::from_millis(500),
        "expected early exit on cancellation (<500ms), got {elapsed:?}"
    );
    for (i, output) in outputs.iter().enumerate() {
        let output = output.as_ref().expect("execute should not error");
        assert!(
            output.is_error,
            "tool {i} should report cancellation as is_error=true"
        );
        assert!(
            output.text_content().starts_with("canceled:"),
            "tool {} should report cancellation, got {:?}",
            i,
            output.content
        );
    }
}

/// A note is an item of its own, read behind Meka's label, and never rides beside a reference:
/// the wire rejects text in a result that carries one.
#[test]
fn a_note_never_joins_a_result_made_of_references() {
    let mut textual = ToolOutput::text("done".to_string(), false);
    textual.push_note("note".to_string());
    assert_eq!(textual.content.len(), 2);
    assert_eq!(
        ContentBlock::tool_result_text_content(&textual.content),
        "done\n\n[Meka harness] note"
    );

    let mut referenced = ToolOutput::text(String::new(), false);
    referenced.content = vec![ToolResultContent::ToolReference {
        tool_name: "mcp__x__y".to_string(),
    }];
    referenced.push_note("note".to_string());
    assert_eq!(referenced.content.len(), 1, "{:?}", referenced.content);
}

#[test]
fn builtin_primary_param_checklist() {
    assert_eq!(
        builtin_primary_param(
            "checklist_edit",
            &serde_json::json!({ "id": 2, "status": "completed" })
        ),
        Some("#2 completed".to_string())
    );
    assert_eq!(
        builtin_primary_param(
            "checklist_edit",
            &serde_json::json!({ "id": 2, "text": "x" })
        ),
        Some("#2".to_string())
    );
    assert!(builtin_primary_param("checklist_edit", &serde_json::json!({})).is_none());
    assert_eq!(
        builtin_primary_param(
            "checklist_add",
            &serde_json::json!({ "items": ["one", {"text": "two"}] })
        ),
        Some("one".to_string()),
        "object items have no short form, so the strings among them are shown"
    );
    assert!(builtin_primary_param("checklist_read", &serde_json::json!({})).is_none());
}

#[test]
fn builtin_primary_param_skill() {
    let input = serde_json::json!({"name": "setup-postgres"});
    assert_eq!(
        builtin_primary_param("skill_read", &input).as_deref(),
        Some("setup-postgres")
    );
}

/// A cancellation has to say what it canceled. `task_cancel` declares neither `id` nor `all`
/// as required, so without a rule it renders as a bare tool name.
#[test]
fn builtin_primary_param_task_cancel() {
    assert_eq!(
        builtin_primary_param("task_cancel", &serde_json::json!({"id": "7f3a1c22"})).as_deref(),
        Some("7f3a1c22")
    );
    assert_eq!(
        builtin_primary_param("task_cancel", &serde_json::json!({"all": true})).as_deref(),
        Some("all")
    );
    // `all: false` alongside an id is the ordinary single cancel, not a bulk one.
    assert_eq!(
        builtin_primary_param(
            "task_cancel",
            &serde_json::json!({"id": "7f3a1c22", "all": false})
        )
        .as_deref(),
        Some("7f3a1c22")
    );
    assert_eq!(
        builtin_primary_param("task_cancel", &serde_json::json!({})),
        None
    );
}

/// The four MCP meta-tools that address a server deliberately show the object rather than the
/// server, which is where the map departs from what `required[0]` would have picked.
///
/// Written down because the departure looks like an oversight from the schema's side: reading
/// `mcp_resource_read`'s `"required": ["server", "uri"]` alone, `server` is the obvious answer.
/// It is also the useless one, identical across every call to a given server.
#[test]
fn builtin_primary_param_mcp_meta_tools_show_the_object() {
    let addressed = serde_json::json!({"server": "ida", "uri": "file:///tmp/a.i64"});
    for name in [
        "mcp_resource_read",
        "mcp_resource_subscribe",
        "mcp_resource_unsubscribe",
    ] {
        assert_eq!(
            builtin_primary_param(name, &addressed).as_deref(),
            Some("file:///tmp/a.i64"),
            "{name}"
        );
    }
    assert_eq!(
        builtin_primary_param(
            "mcp_prompt_get",
            &serde_json::json!({"server": "ida", "name": "explain"})
        )
        .as_deref(),
        Some("explain")
    );
    // The two list tools take only `server`, and it is optional: listing every server is the
    // documented default, and has nothing specific to show.
    assert_eq!(
        builtin_primary_param("mcp_resource_list", &serde_json::json!({"server": "ida"}))
            .as_deref(),
        Some("ida")
    );
    assert_eq!(
        builtin_primary_param("mcp_prompt_list", &serde_json::json!({})),
        None
    );
}

/// `context_compact` declares no `required`, so its rule names the argument it is shown by, or
/// the call would render bare on every surface.
#[test]
fn builtin_primary_param_context_compact() {
    assert_eq!(
        builtin_primary_param(
            "context_compact",
            &serde_json::json!({"instructions": "keep the design decisions"})
        )
        .as_deref(),
        Some("keep the design decisions")
    );
    assert_eq!(
        builtin_primary_param(
            "context_compact",
            &serde_json::json!({"keep_recent": false})
        ),
        None
    );
}

/// The whole path the indicator actually uses, not just the built-in map.
#[test]
fn resolve_primary_param_renders_a_task_cancellation() {
    assert_eq!(
        resolve_primary_param("task_cancel", &serde_json::json!({"id": "7f3a1c22"})).as_deref(),
        Some("7f3a1c22")
    );
}

#[test]
fn builtin_primary_param_names_each_tool_s_primary_argument() {
    let input = serde_json::json!({"command": "ls", "path": "/tmp"});
    assert_eq!(
        builtin_primary_param("shell_execute", &input).as_deref(),
        Some("ls")
    );
    assert_eq!(
        builtin_primary_param("file_read", &input).as_deref(),
        Some("/tmp")
    );
    assert_eq!(builtin_primary_param("unknown_tool", &input), None);
}

#[test]
fn builtin_primary_param_missing() {
    let input = serde_json::json!({"other": "value"});
    assert_eq!(builtin_primary_param("shell_execute", &input), None);
}

#[test]
fn builtin_primary_param_render_image_from_scratchpad() {
    let input = serde_json::json!({"from_scratchpad": "frame4"});
    assert_eq!(
        builtin_primary_param("image_render", &input).as_deref(),
        Some("frame4")
    );
}

#[test]
fn builtin_primary_param_render_image_inline_base64() {
    let input = serde_json::json!({"base64": "iVBOR..."});
    assert_eq!(
        builtin_primary_param("image_render", &input).as_deref(),
        Some("<inline base64>")
    );
}

#[test]
fn builtin_primary_param_render_image_from_scratchpad_takes_precedence() {
    let input = serde_json::json!({"from_scratchpad": "frame4", "base64": "iVBOR..."});
    assert_eq!(
        builtin_primary_param("image_render", &input).as_deref(),
        Some("frame4")
    );
}

#[test]
fn builtin_primary_param_render_image_empty() {
    let input = serde_json::json!({});
    assert_eq!(builtin_primary_param("image_render", &input), None);
}

/// An MCP tool is shown by the call's first argument that is text, else its first that reads
/// as text, in the order the model wrote them, whatever its schema says, so a call replayed
/// from the log, where no schema is at hand, reads as it did live.
#[test]
fn an_mcp_call_is_shown_by_its_first_argument_that_reads_as_text() {
    let shown =
        |input: serde_json::Value| resolve_primary_param("mcp__exa__web_search_exa", &input);
    assert_eq!(
        shown(serde_json::json!({"query": "ratatui", "numResults": 5})).as_deref(),
        Some("ratatui")
    );
    assert_eq!(
        shown(serde_json::json!({"limit": 10, "recursive": true, "query": "rust"})).as_deref(),
        Some("rust"),
        "a number or a flag ahead of the text is not what the call is for"
    );
    assert_eq!(
        shown(serde_json::json!({"options": {"deep": true}, "query": "ratatui"})).as_deref(),
        Some("ratatui"),
        "an object has no short form, so the next argument is taken"
    );
    assert_eq!(
        shown(serde_json::json!({"query": "", "urls": ["https://a.example", "https://b.example"]}))
            .as_deref(),
        Some("https://a.example, https://b.example")
    );
    assert_eq!(
        shown(serde_json::json!({"count": 42})).as_deref(),
        Some("42")
    );
    assert_eq!(shown(serde_json::json!({"config": {"nested": 1}})), None);
    assert_eq!(shown(serde_json::json!({})), None);
    assert_eq!(
        shown(serde_json::json!({
            "background": true,
            "scratchpad": "results",
            "query": "  ",
            "topic": "ratatui"
        }))
        .as_deref(),
        Some("ratatui"),
        "Meka's own arguments and a blank one are not the call's to be shown by"
    );
    assert_eq!(
        shown(serde_json::json!({"background": "#fff"})).as_deref(),
        Some("#fff"),
        "a tool's own `background`, which is no flag, is its argument"
    );
}

/// A built-in is shown by the argument its rule names, never by whichever came first: the map
/// is the whole rule for the names Meka owns.
#[test]
fn a_built_in_is_shown_by_its_rule_alone() {
    let input = serde_json::json!({"path": "/ignored", "command": "ls -la"});
    assert_eq!(
        resolve_primary_param("shell_execute", &input).as_deref(),
        Some("ls -la")
    );
    assert_eq!(
        resolve_primary_param("file_read", &serde_json::json!({"start": 3})),
        None
    );
    assert_eq!(
        resolve_primary_param("not_a_tool", &serde_json::json!({"anything": "here"})),
        None
    );
}

/// The agent pre-resolves the primary argument through [`crate::resolve_primary_param`] and ships
/// it on [`EngineEvent::ToolCallStarted`], so no host needs the tool's JSON Schema. End-to-end
/// emission from `Agent::run_turn` is covered by `crates/meka/tests/acp.rs`.
#[tokio::test]
async fn tool_call_started_carries_resolved_display_summary() {
    let recorder = Recorder::new();
    let input = serde_json::json!({"path": "/etc/hosts"});
    let display_summary = crate::resolve_primary_param("file_read", &input);
    assert_eq!(display_summary.as_deref(), Some("/etc/hosts"));
    recorder
        .emit(EngineEvent::ToolCallStarted {
            id: "call_1".to_string(),
            name: "file_read".to_string(),
            input: input.clone(),
            display_summary: display_summary.clone(),
            unparsed: None,
        })
        .await;
    let events = recorder.events();
    assert_eq!(events.len(), 1);
    match &events[0] {
        EngineEvent::ToolCallStarted {
            display_summary, ..
        } => {
            assert_eq!(display_summary.as_deref(), Some("/etc/hosts"));
        }
        other => panic!("expected ToolCallStarted; got {other:?}"),
    }
}
