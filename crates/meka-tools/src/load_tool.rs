//! The three registry meta-tools. `tool_load` makes a deferred tool's full schema visible to the
//! model on subsequent turns: the active tool set is derived by scanning the conversation for its
//! successful calls ([`crate::load_tool::loaded_tool_names`]), so its
//! `execute` only renders the description and schema as `tool_result` text and never mutates the
//! registry. `tool_search` finds a tool by keyword across names and descriptions, deferred ones
//! included, and is what a wire with a search item of its own declares as that item. Both say
//! what a call would do at the session's live level, through the door dispatch uses, so a model
//! never loads a tool only to find the call refused. `tool_call` names the call
//! of a deferred tool where a loaded one never joins the array: the dispatch door runs the call
//! it names ([`named_call`]) in its place, so the tool itself answers only the call that door
//! leaves it, one that names no tool, itself, or a tool that is not deferred.

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use async_trait::async_trait;
use meka_base::{
    conversation::{ContentBlock, Conversation, Event, Message, ToolResultContent},
    error::{MekaError, Result},
    permission::{Permission, SharedPermission},
};
use meka_provider::{DeferredToolDelivery, Loader, ToolDefinition};

use super::{
    Admission, BACKGROUND_PARAMETER, LOAD_TOOL_NAME, SCRATCHPAD_PARAMETER, SEARCH_TOOL_NAME,
    SpillHint, TOOL_SEARCH_MAX_RESULTS, Tool, ToolOutput,
    registry::{Found, RegistryHandle, RegistryView, rejected_name_refusal},
    util::{optional_bool, optional_object, optional_str, require_str, string_or_list},
};

/// Name of the tool a deferred tool is called through where a loaded one never joins the array;
/// see [`DeferredToolDelivery::Indirect`].
pub const CALL_TOOL_NAME: &str = "tool_call";

/// Whether `name` is one of the tools that exist for deferred tools alone: to find, load and
/// call them.
pub fn is_discovery_tool(name: &str) -> bool {
    name == LOAD_TOOL_NAME || name == SEARCH_TOOL_NAME || name == CALL_TOOL_NAME
}

/// Whether the model is shown the tool `name` under `delivery`: every tool but a discovery
/// tool the delivery has no use for. `tool_search` has one under every delivery, as Meka's
/// function or as the wire's own item under that name; `tool_load` unless that item is what
/// loads; `tool_call` where a loaded tool is called through it. The one rule the request, the
/// context block, a search's matches, a load's answer and the dispatch door's answer to a call
/// of a discovery tool are read by, so none shows the model a tool another withholds.
pub(crate) fn is_shown_under(delivery: DeferredToolDelivery, name: &str) -> bool {
    match name {
        LOAD_TOOL_NAME => !delivery.loads_by_search(),
        CALL_TOOL_NAME => delivery.calls_indirectly(),
        _ => true,
    }
}

/// What the model does in place of a discovery tool its delivery does not show.
pub(super) enum Instead<'a> {
    /// Call a tool by its own name: the one a `tool_call` named, where it named one.
    CallByName(Option<&'a str>),
    /// Load a tool by exact name with the tool that loads here, where the model has one.
    LoadWith(Option<Loader>),
}

/// What a load or a call of the discovery tool `name`, which no request carries, is answered with:
/// what the model does `instead`.
pub(super) fn not_shown_refusal(name: &str, instead: Instead<'_>) -> String {
    let instead = match instead {
        Instead::CallByName(Some(tool)) => format!(": call '{tool}' by its own name"),
        Instead::CallByName(None) => ": call a loaded tool by its own name".to_string(),
        Instead::LoadWith(Some(loader)) => format!(
            ": `{}` loads a tool named in `{}`",
            loader.tool(),
            loader.argument()
        ),
        Instead::LoadWith(None) => String::new(),
    };
    format!("tool '{name}' is not used on this profile{instead}.")
}

/// What the model is offered of the registry at one moment, read under the registry's locks.
struct Offered {
    /// The tools a search or the hint for a mistyped name may answer with
    /// ([`super::registry::Carried::offered`]).
    tools: Vec<Arc<dyn Tool>>,
    /// The names among them that are deferred to the model.
    deferred: HashSet<String>,
    /// How the model loads one of those; `None` with nothing deferred.
    loader: Option<Loader>,
    /// Whether the model has `tool_search`.
    searches: bool,
}

/// Meta-tool that makes a deferred tool's schema visible for use. Held by the
/// [`super::ToolRegistry`] like any other tool, so the same `Arc` lifecycle applies.
#[derive(Clone)]
pub(super) struct LoadToolTool {
    /// The registry it loads from, read at call time as a request reads it: what it defers, by the
    /// delivery of the profile the session has published now, why a name finds nothing there, and
    /// the level a call is judged against, as dispatch judges it.
    pub(super) registry: RegistryHandle,
    /// The session's live level and approvals switch, read at call time as dispatch reads them, so
    /// a result says what a call would do now rather than at registration.
    pub(super) permission: SharedPermission,
    /// The registry's switch for the `background` property, so the schema a load shows as text is
    /// the one the array would declare.
    pub(super) background_enabled: Arc<std::sync::atomic::AtomicBool>,
}

impl LoadToolTool {
    /// What the model is offered of the registry now.
    fn offered(registry: &RegistryView) -> Offered {
        registry.carried(|carried| Offered {
            tools: carried
                .offered()
                .map(|entry| Arc::clone(&entry.tool))
                .collect(),
            deferred: carried
                .deferred()
                .iter()
                .map(|entry| entry.definition.name.clone())
                .collect(),
            loader: carried.loads_with(),
            searches: carried.offers(SEARCH_TOOL_NAME),
        })
    }

    /// The message for a name that resolved to nothing: the edit-distance hint when an offered
    /// name is close, else the keyword matches for the name, so a model that typed a bare word gets
    /// the tools that word finds rather than a dead end.
    fn not_registered(&self, name: &str, registry: &RegistryView) -> String {
        let offered = Self::offered(registry);
        let names: Vec<String> = offered
            .tools
            .iter()
            .map(|tool| tool.definition().name)
            .collect();
        let hint = crate::did_you_mean_hint(name, names.iter().map(String::as_str));
        let search = if offered.searches {
            format!(", or search with `{SEARCH_TOOL_NAME}`")
        } else {
            String::new()
        };
        let mut message = format!(
            "tool '{name}' is not registered.{hint} Check the names listed under `[Tool \
             discovery]` in the conversation context{search}."
        );
        if hint.is_empty()
            && let Some((matches, _)) = render_search(
                &offered.tools,
                &offered.deferred,
                &self.registry,
                &self.permission,
                &deferred_note(offered.loader, self.registry.delivery()),
                name,
            )
        {
            message.push_str("\n\n");
            message.push_str(&matches);
        }
        message
    }
}

#[async_trait]
impl Tool for LoadToolTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: LOAD_TOOL_NAME.to_string(),
            description: "Load schemas by exact tool name or a list of names. The result reports \
                permission eligibility; loading does not grant permission to execute."
                .to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "name": {
                        "type": ["string", "array"],
                        "items": {"type": "string"},
                        "description": format!(
                            "Exact name of the tool to load, or an array of up to {} names.",
                            crate::MAX_LOAD_TOOL_BATCH,
                        ),
                    }
                },
                "required": ["name"]
            }),
            ..Default::default()
        }
    }

    fn required_permission(&self) -> Permission {
        Permission::Read
    }

    /// A load's answer is the schema, under every delivery: an entry the call named would take
    /// its place, and a session moved onto a profile that reads a loaded schema as text would
    /// count the tool loaded with only the entry's name in view.
    fn keeps_result_inline(&self) -> bool {
        true
    }

    async fn execute(
        &self,
        input: serde_json::Value,
        _context: crate::ToolContext,
    ) -> Result<ToolOutput> {
        self.load(&input, LOAD_TOOL_NAME).await
    }
}

impl LoadToolTool {
    /// Load the tools `input` names in `name`, answering a call of the tool `called`: `tool_load`,
    /// or the `tool_search` that names them where the wire's own search item loads.
    async fn load(&self, input: &serde_json::Value, called: &str) -> Result<ToolOutput> {
        // The live door reads by the one rule every list is read by, refusing an entry that is
        // not a name; `load_tool_names` below reads the same call the way it reads a recorded one.
        let Some(asked) = string_or_list(input, "name", LOAD_TOOL_NAME)? else {
            return Err(MekaError::ToolExecution {
                tool_name: LOAD_TOOL_NAME.to_string(),
                message: "missing 'name' parameter".to_string(),
            });
        };
        if asked.is_empty() {
            return Err(MekaError::ToolExecution {
                tool_name: LOAD_TOOL_NAME.to_string(),
                message: "'name' names no tool; give a name or a list of names".to_string(),
            });
        }
        let names = crate::load_tool_names(input);

        let Some(registry) = self.registry.upgrade() else {
            return Ok(ToolOutput::failed("tool registry is no longer available."));
        };

        let delivery = self.registry.delivery();
        let mut outcomes = Vec::with_capacity(names.len());
        for name in &names {
            outcomes.push(self.resolve(name, &registry, delivery).await);
        }
        let failed = outcomes
            .iter()
            .filter(|outcome| matches!(outcome, Loaded::Failed(_)))
            .count();
        let resolved = outcomes.len() - failed;
        let loaded = outcomes
            .iter()
            .filter(|outcome| matches!(outcome, Loaded::Schema(_) | Loaded::Reference(_)))
            .count();
        // What the answer says, one section per name: with the schemas, or without them where
        // the batch loads nothing.
        let said = |with_schemas: bool| -> String {
            outcomes
                .iter()
                .filter_map(|outcome| match outcome {
                    Loaded::Failed(words) | Loaded::Active(words) => Some(words.as_str()),
                    Loaded::Schema(schema) if with_schemas => Some(schema.as_str()),
                    Loaded::Schema(_) | Loaded::Reference(_) => None,
                })
                .collect::<Vec<_>>()
                .join("\n\n---\n\n")
        };

        // Say so when the cap bit. Loading 10 of 15 while reporting success would leave the model
        // believing it holds five schemas it has never seen.
        let dropped = crate::requested_tool_names(input)
            .len()
            .saturating_sub(names.len());
        // Where a loaded tool does not join the array, what shows the model a schema is this
        // result, and a result that answered for part of a batch would record every name the
        // call asked for: one that did not resolve then counts as loaded when its tool appears,
        // with no schema ever shown. So a batch that cannot be answered whole (a name that
        // resolved to nothing, a batch past the cap) loads nothing and says why, as an error so
        // no name is recorded. Where a loaded tool joins the array a name recorded early only
        // joins it once the tool is there, declared and typed, so the rest of a batch loads.
        if !delivery.appends_loaded() && resolved > 0 && (failed > 0 || dropped > 0) {
            let remedy = if dropped > 0 {
                format!(
                    "nothing was loaded: a call loads at most {} names. Call `{called}` again \
                     with at most that many.",
                    crate::MAX_LOAD_TOOL_BATCH
                )
            } else {
                format!(
                    "nothing was loaded. Call `{called}` again with the names that are \
                     registered."
                )
            };
            let mut words = said(false);
            if !words.is_empty() {
                words.push_str("\n\n---\n\n");
            }
            words.push_str(&crate::failure_text(remedy));
            return Ok(ToolOutput::text(words, true));
        }
        // The wire expands a reference into the definition where the result sits, and takes a
        // result made of references alone: text beside one is rejected ("Tool definitions/code
        // execution functions cannot be mixed with other content"). So a load the references
        // answer says nothing else.
        let references: Vec<ToolResultContent> = outcomes
            .iter()
            .filter_map(|outcome| match outcome {
                Loaded::Reference(name) => Some(ToolResultContent::ToolReference {
                    tool_name: name.clone(),
                }),
                _ => None,
            })
            .collect();
        if !references.is_empty() {
            let mut output = ToolOutput::text(String::new(), false);
            output.content = references;
            return Ok(output);
        }
        // A completely failed load says only why.
        if resolved == 0 {
            return Ok(ToolOutput::text(said(true), true));
        }
        let capped = if dropped > 0 {
            format!(
                " Only the first {} names were loaded; {} more were not. Call `{called}` again \
                 for those.",
                crate::MAX_LOAD_TOOL_BATCH,
                dropped,
            )
        } else {
            String::new()
        };
        // Only a schema this call loaded onto a wire that appends joins a request; one already
        // active is there, and one shown as text stays text, which the discovery text says how to
        // call.
        let next = if delivery.appends_loaded() && loaded > 0 {
            "Resolved schemas are available on your next model request within this turn. "
        } else {
            ""
        };
        // Errors are reported per name, but the call only *fails* when nothing resolved: a batch
        // that loaded three of four tools must stay non-error so the three are recorded as active.
        let mut output = ToolOutput::text(
            format!(
                "{}\n\n{next}Loading does not grant permission to execute.{capped}",
                said(true)
            ),
            false,
        );
        if delivery.loads_as_text_alone() {
            output.spill_hint = SpillHint::shown_whole();
        }
        Ok(output)
    }
}

/// What a load made of one name.
enum Loaded {
    /// The name resolved to nothing the model can load: why.
    Failed(String),
    /// A tool that is not deferred, so its schema is in the request already: the sentence that
    /// says so, with what a call would do.
    Active(String),
    /// A deferred tool where a load answers with text: its description and schema.
    Schema(String),
    /// A deferred tool where a load answers by reference: its name.
    Reference(String),
}

impl LoadToolTool {
    /// What a load of `name` comes to under `delivery`.
    async fn resolve(
        &self,
        name: &str,
        registry: &RegistryView,
        delivery: DeferredToolDelivery,
    ) -> Loaded {
        let failed = |failure: String| Loaded::Failed(crate::failure_text(failure));
        let (tool, is_deferred) = match registry.carried(|carried| carried.find(name)) {
            Found::Nothing => {
                return failed(match registry.server_reason(name).await {
                    Some(reason) => reason,
                    None => self.not_registered(name, registry),
                });
            }
            Found::Rejected => return failed(rejected_name_refusal(name)),
            // In no request on this profile, so "already in the API catalog" would send the
            // model to call a tool it was never given.
            Found::Active(_) if !is_shown_under(delivery, name) => {
                let instead = if name == CALL_TOOL_NAME {
                    Instead::CallByName(None)
                } else {
                    Instead::LoadWith(registry.carried(|carried| carried.loads_with()))
                };
                return failed(not_shown_refusal(name, instead));
            }
            Found::Active(tool) => (tool, false),
            Found::Deferred(tool) => (tool, true),
        };
        // Stated for an active tool as well: "call it directly" without the level would send
        // the model into a refusal `tool_search` would have named.
        let status = callability(&self.registry, name, &*tool, &self.permission);
        // An active tool's schema is in the request, so this is a no-op success: the scanner
        // records a name that was already there.
        if !is_deferred {
            return Loaded::Active(format!(
                "Tool '{name}' is already in the API catalog and {status}."
            ));
        }
        if delivery.loads_by_reference() {
            return Loaded::Reference(name.to_string());
        }
        let mut definition = tool.definition();
        let background = self
            .background_enabled
            .load(std::sync::atomic::Ordering::Relaxed);
        crate::declare_background(&mut definition, &*tool, background);
        let schema = serde_json::to_string_pretty(&definition.parameters)
            .unwrap_or_else(|_| definition.parameters.to_string());
        Loaded::Schema(format!(
            "# {}\n\nThis tool {}.\n\n{}\n\n## Schema\n\n```json\n{}\n```",
            name, status, definition.description, schema,
        ))
    }
}

/// Meta-tool that finds a tool by keyword, and loads by name where the wire's own search item has
/// one door for both.
pub(super) struct ToolSearchTool {
    /// The `tool_load` this search answers `names` through, and whose handles it searches with: a
    /// wire's own search item takes `names` where Meka's function tool takes `tool_load`.
    pub(super) tool_load: LoadToolTool,
}

#[async_trait]
impl Tool for ToolSearchTool {
    fn definition(&self) -> ToolDefinition {
        // Read at call time, as dispatch reads it for the advisory: the shape is the delivery's.
        search_definition(self.tool_load.registry.delivery())
    }

    fn required_permission(&self) -> Permission {
        Permission::Read
    }

    /// Where a search loads what it finds, its answer is the load: an entry the call named would
    /// take the references' place, and the model would be told of a success that loaded nothing.
    /// Where it only finds, the answer is a list the model asked to read now. So one rule holds
    /// under every delivery.
    fn keeps_result_inline(&self) -> bool {
        true
    }

    async fn execute(
        &self,
        input: serde_json::Value,
        _context: crate::ToolContext,
    ) -> Result<ToolOutput> {
        let delivery = self.tool_load.registry.delivery();
        // Where the endpoint's own search item is the one door that loads, a call naming tools is
        // a load, whatever else it says; elsewhere `names` is not declared, and the dispatch door
        // answers a call that carries nothing else ([`misplaced_names_refusal`]).
        if delivery.loads_by_search()
            && let Some(names) = string_or_list(&input, "names", SEARCH_TOOL_NAME)?
            && !names.is_empty()
        {
            return self
                .tool_load
                .load(&serde_json::json!({ "name": names }), SEARCH_TOOL_NAME)
                .await;
        }
        let Some(registry) = self.tool_load.registry.upgrade() else {
            return Ok(ToolOutput::failed("tool registry is no longer available."));
        };
        // `require_str` refuses a missing or blank query, so the matcher never sees an empty one.
        let query = require_str(&input, "query", SEARCH_TOOL_NAME)?
            .trim()
            .to_string();
        let offered = LoadToolTool::offered(&registry);
        let Some((text, matched_deferred)) = render_search(
            &offered.tools,
            &offered.deferred,
            &self.tool_load.registry,
            &self.tool_load.permission,
            &deferred_note(offered.loader, delivery),
            &query,
        ) else {
            return Ok(ToolOutput::failed(format!("no tool matches '{query}'.")));
        };
        // On a wire a load answers by reference, every deferred match is loaded with the answer,
        // as a reference the wire expands into the definition: a search is then one round trip,
        // not two. The references stand alone, since the wire rejects text beside them; an active
        // match is in the model's catalog already.
        if delivery.loads_by_reference() && !matched_deferred.is_empty() {
            let mut output = ToolOutput::text(String::new(), false);
            output.content = matched_deferred
                .into_iter()
                .map(|tool_name| ToolResultContent::ToolReference { tool_name })
                .collect();
            return Ok(output);
        }
        Ok(ToolOutput::text(text, false))
    }
}

/// `tool_search` as a request declares it under `delivery`: Meka's function, which finds, or the
/// wire's own search item under the same name, which finds and loads by name. Chosen from the live
/// delivery wherever the definition is handed out, so no request carries another delivery's
/// description or parameters, and the dispatch of its calls is held to the shape the request
/// declared. Where it names `tool_load`, nothing else loads, so a request that carries
/// `tool_search` carries that too.
pub(super) fn search_definition(delivery: DeferredToolDelivery) -> ToolDefinition {
    const QUERY: &str = "Words to look for in tool names and descriptions.";
    let finds = format!(
        "Search every registered tool by keyword, deferred tools included: the words in `query` \
         are matched against tool names and descriptions, near misses tolerated, best matches \
         first, up to {TOOL_SEARCH_MAX_RESULTS} per call."
    );
    let says = "Each result says whether your current permission level allows a call and \
                whether the tool is deferred.";
    let (description, parameters) = if delivery.loads_by_search() {
        // The item is the one tool whose result declares a definition on such a wire, so it takes
        // `names` beside `query`.
        (
            "Find deferred tools by keyword, or load them by exact name from the catalog. Every \
             tool returned becomes callable."
                .to_string(),
            serde_json::json!({
                "type": "object",
                "properties": {
                    "query": {"type": "string", "description": QUERY},
                    "names": {
                        "type": "array",
                        "items": {"type": "string"},
                        "description": "Exact tool names to load instead of searching.",
                    },
                },
            }),
        )
    } else {
        let description = if delivery.loads_by_reference() {
            format!("{finds} A deferred tool it finds is loaded and becomes callable.")
        } else if delivery.loads_as_text_alone() {
            format!("{finds} {says} `{LOAD_TOOL_NAME}` shows a deferred tool's schema.")
        } else {
            format!(
                "{finds} {says} Use `{LOAD_TOOL_NAME}` when its schema is absent from the API \
                 catalog."
            )
        };
        (
            description,
            serde_json::json!({
                "type": "object",
                "properties": {
                    "query": {"type": "string", "description": QUERY},
                },
                "required": ["query"],
            }),
        )
    };
    ToolDefinition {
        name: SEARCH_TOOL_NAME.to_string(),
        description,
        parameters,
        ..Default::default()
    }
}

/// What a search says of a deferred match beyond that it is one: how `loader` shows or loads its
/// schema under `delivery`. Nothing with no loader, where no match is deferred.
fn deferred_note(loader: Option<Loader>, delivery: DeferredToolDelivery) -> String {
    let Some(loader) = loader else {
        return String::new();
    };
    let tool = loader.tool();
    match loader {
        Loader::Load if delivery.loads_as_text_alone() => {
            format!("; deferred: `{tool}` shows its schema")
        }
        Loader::Load => {
            format!("; deferred: use `{tool}` if its schema is absent from the API catalog")
        }
        Loader::SearchByNames | Loader::SearchByQuery => format!(
            "; deferred: `{tool}` loads it by name in `{}`",
            loader.argument()
        ),
    }
}

/// What a `tool_search` that names tools in `names` and has no query is refused with where only
/// its query is read, `loader` being how the model loads a tool there; `None` for any other call. A
/// model that learned `names` where the search item loads keeps sending it after the session
/// moves, and a complaint about the query would not say what loads.
pub(super) fn misplaced_names_refusal(input: &serde_json::Value, loader: Loader) -> Option<String> {
    let instead = match loader {
        Loader::SearchByNames => return None,
        Loader::Load => format!("load a tool by exact name with `{}`", loader.tool()),
        Loader::SearchByQuery => {
            format!("load a tool by its exact name in `{}`", loader.argument())
        }
    };
    let names_tools = matches!(
        string_or_list(input, "names", SEARCH_TOOL_NAME),
        Ok(Some(names)) if !names.is_empty()
    );
    let has_no_query = matches!(optional_str(input, "query", SEARCH_TOOL_NAME), Ok(None));
    (names_tools && has_no_query)
        .then(|| format!("`names` loads nothing on this profile: {instead}."))
}

/// Meta-tool a deferred tool is called through where a loaded one never joins the array. The
/// dispatch door runs the call it names in its place, ahead of every check ([`named_call`]), so
/// this answers only the call that door leaves it: one that names no tool, itself, or a tool
/// that is not deferred.
pub(super) struct ToolCallTool;

#[async_trait]
impl Tool for ToolCallTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: CALL_TOOL_NAME.to_string(),
            description: "Call a deferred tool by its exact name.".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "name": {
                        "type": "string",
                        "description": "Exact name of the deferred tool.",
                    },
                    "arguments": {
                        "type": "object",
                        "description": "The tool's arguments, as its schema defines them. \
                                        Default: none.",
                    },
                },
                "required": ["name"]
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
        _context: crate::ToolContext,
    ) -> Result<ToolOutput> {
        let name = require_str(&input, "name", CALL_TOOL_NAME)?;
        optional_object(&input, "arguments", CALL_TOOL_NAME)?;
        // The dispatch door runs a call that names a deferred tool as that call, and answers one
        // that names no tool the model can reach itself, so a name that reaches here is an active
        // tool's.
        Ok(ToolOutput::failed(if name == CALL_TOOL_NAME {
            "`tool_call` calls a deferred tool, not itself; name that tool.".to_string()
        } else {
            format!("'{name}' is not a deferred tool; call it by its own name.")
        }))
    }
}

/// The call a `tool_call` names: the tool, and the arguments it carries.
pub struct NamedCall<'a> {
    /// The tool the call names, as the model wrote it.
    pub name: &'a str,
    arguments: Option<&'a serde_json::Map<String, serde_json::Value>>,
}

impl<'a> NamedCall<'a> {
    /// A call of `name` with nothing said of its arguments, for a name no tool answers to.
    pub(super) const fn of_name(name: &'a str) -> Self {
        Self {
            name,
            arguments: None,
        }
    }

    /// The arguments the named tool is called with: an empty object when the call states none.
    pub fn arguments(&self) -> serde_json::Value {
        serde_json::Value::Object(self.arguments.cloned().unwrap_or_default())
    }
}

/// What a call of `name` with `input` names: for a `tool_call`, the tool with the arguments it
/// carries. `None` for a call of any other tool, and for a `tool_call` that names no call: no name,
/// itself, or arguments that are not an object. Read through the shared readers, with a refusal of
/// theirs read as no call, since a recorded call may hold anything.
pub(crate) fn named_call<'a>(name: &str, input: &'a serde_json::Value) -> Option<NamedCall<'a>> {
    if name != CALL_TOOL_NAME {
        return None;
    }
    let named = named_tool(input)?;
    let arguments = optional_object(input, "arguments", CALL_TOOL_NAME).ok()?;
    Some(NamedCall {
        name: named,
        arguments,
    })
}

/// The tool `input`, a `tool_call`'s, names, whatever its `arguments` are: `None` for no name
/// and for itself. What a refusal of the call names, where the arguments need not have parsed.
pub(super) fn named_tool(input: &serde_json::Value) -> Option<&str> {
    optional_str(input, "name", CALL_TOOL_NAME)
        .ok()
        .flatten()
        .filter(|named| *named != CALL_TOOL_NAME)
}

/// What a `tool_call` that carries a key beside `name` and `arguments` is refused with, or `None`
/// for one that carries none there.
pub(super) fn misplaced_key_refusal(input: &serde_json::Value) -> Option<String> {
    misplaced_key(input).map(|key| {
        format!(
            "`{key}` is not read: a `{CALL_TOOL_NAME}` takes `name` and `arguments`, and the \
             tool's own arguments go inside `arguments`."
        )
    })
}

/// The key `input`, a `tool_call`'s, carries beside `name` and `arguments`. Whatever the model
/// wrote there, a flattened argument, a misspelling of `arguments`, `background` or `scratchpad`,
/// is the named call's to carry, inside `arguments`, where its own doors read it. Beside
/// `arguments` no door reads it, so the named tool would run without it and say nothing. Of Meka's
/// own two keys, a `background` that is `false` and a `scratchpad` that names no entry ask for
/// nothing and are let through, a value of the wrong type not among them.
fn misplaced_key(input: &serde_json::Value) -> Option<&str> {
    let asks_nothing = |key: &str| match key {
        "name" | "arguments" => true,
        BACKGROUND_PARAMETER => matches!(
            optional_bool(input, BACKGROUND_PARAMETER, CALL_TOOL_NAME),
            Ok(None | Some(false))
        ),
        SCRATCHPAD_PARAMETER => matches!(
            optional_str(input, SCRATCHPAD_PARAMETER, CALL_TOOL_NAME),
            Ok(None)
        ),
        _ => false,
    };
    input
        .as_object()?
        .keys()
        .map(String::as_str)
        .find(|key| !asks_nothing(key))
}

/// What the permission door says about a call of `name`, the tool `tool` of `registry`, now, in one
/// clause: the decision is [`RegistryHandle::admission_of`]'s, the one dispatch makes. Only the
/// wording distinguishes the door's two reasons, by the same `allows` it consulted: a level the
/// call is above, or a boundary `workspace` cannot apply to a tool that runs outside Meka's
/// confinement.
///
/// "Allowed" and "would need", not "runs" and "is submitted": a tool may still refuse on its own
/// terms once called (a shell with no sandbox, a path outside the roots), and those doors take the
/// arguments, which a search does not have.
fn callability(
    registry: &RegistryHandle,
    name: &str,
    tool: &dyn Tool,
    permission: &SharedPermission,
) -> String {
    let required = registry.required_permission_of(name, tool);
    let level = permission.get();
    let approvals = permission.approvals();
    let reason = if level.allows(required) {
        format!("cannot be confined at `{level}`")
    } else {
        format!("is above your level (requires `{required}`, you are at `{level}`)")
    };
    match registry.admission_of(name, tool, level, approvals) {
        Admission::Run => "is allowed at your level".to_string(),
        Admission::Ask => format!("{reason}; a call would need the user's approval"),
        Admission::Refuse(_) => format!("{reason}; a call is refused"),
    }
}

/// Points a query that is a tool's whole name, or its final `__` segment, earns on top of its
/// terms: past every keyword score a query of that many terms can reach, so the tool asked for by
/// name is first however many longer names share its words, and never cut by the result limit.
const EXACT_NAME_SCORE: usize = 1_000;
const EXACT_SEGMENT_SCORE: usize = 500;
/// Points a query term earns against a name or a description, by how it matched: a whole word, a
/// substring, or a word within [`crate::fuzzy_threshold`] edits. A name outranks a
/// description at every rung because a name is what the model will type.
const NAME_WORD_SCORE: usize = 4;
const NAME_SUBSTRING_SCORE: usize = 3;
const NAME_NEAR_MISS_SCORE: usize = 2;
const DESCRIPTION_WORD_SCORE: usize = 2;
const DESCRIPTION_SUBSTRING_SCORE: usize = 1;
const DESCRIPTION_NEAR_MISS_SCORE: usize = 1;

/// One tool a query matched, with the score that ranks it.
struct ToolMatch {
    tool: Arc<dyn Tool>,
    definition: ToolDefinition,
    score: usize,
}

/// Every registered tool `query` matches, best first: by score descending, then the shorter name,
/// then by name.
///
/// The query is lowercased and split into terms on anything that is not a letter or a digit; a
/// tool's name and its full description (not the clipped summary) are split into words the same
/// way. A term scores by its best match against each of the two, name over description and whole
/// word over substring over near miss, and the two are not summed: the better of them is the
/// term's score. Scores sum over terms, a query that is a tool's whole name or final segment adds
/// [`EXACT_NAME_SCORE`] or [`EXACT_SEGMENT_SCORE`], and a tool qualifies above zero. The shorter
/// name breaks a tie because `get_item` and `get_account_item` earn the same words from
/// `get item`, and the shorter one is the one those words name. Shared by `tool_search` and
/// `tool_load`'s miss path: one definition of what a match is.
fn match_tools(tools: &[Arc<dyn Tool>], query: &str) -> Vec<ToolMatch> {
    let lowered = query.trim().to_lowercase();
    let terms: Vec<&str> = words_of(&lowered).collect();
    if terms.is_empty() {
        return Vec::new();
    }
    let mut matches: Vec<ToolMatch> = tools
        .iter()
        .filter_map(|tool| {
            let definition = tool.definition();
            let name = definition.name.to_lowercase();
            let description = definition.description.to_lowercase();
            let mut score: usize = terms
                .iter()
                .map(|term| term_score(term, &name, &description))
                .sum();
            if name == lowered {
                score += EXACT_NAME_SCORE;
            } else if name.rsplit("__").next() == Some(lowered.as_str()) {
                score += EXACT_SEGMENT_SCORE;
            }
            (score > 0).then(|| ToolMatch {
                tool: Arc::clone(tool),
                definition,
                score,
            })
        })
        .collect();
    matches.sort_by(|left, right| {
        right
            .score
            .cmp(&left.score)
            .then_with(|| left.definition.name.len().cmp(&right.definition.name.len()))
            .then_with(|| left.definition.name.cmp(&right.definition.name))
    });
    matches
}

/// The words of `text`: runs of letters and digits.
fn words_of(text: &str) -> impl Iterator<Item = &str> {
    text.split(|character: char| !character.is_alphanumeric())
        .filter(|word| !word.is_empty())
}

/// The better of a term's score against the name and against the description.
fn term_score(term: &str, name: &str, description: &str) -> usize {
    let against = |text: &str, whole: usize, substring: usize, near_miss: usize| -> usize {
        if words_of(text).any(|word| word == term) {
            return whole;
        }
        if text.contains(term) {
            return substring;
        }
        let threshold = crate::fuzzy_threshold(term);
        // Counted in characters, as the threshold is, and banded before the matrix as every other
        // caller of `edit_distance` is: a 2 KB description is hundreds of words per tool.
        let term_chars = term.chars().count();
        if words_of(text).any(|word| {
            term_chars.abs_diff(word.chars().count()) <= threshold
                && crate::edit_distance(term, word) <= threshold
        }) {
            return near_miss;
        }
        0
    };
    against(
        name,
        NAME_WORD_SCORE,
        NAME_SUBSTRING_SCORE,
        NAME_NEAR_MISS_SCORE,
    )
    .max(against(
        description,
        DESCRIPTION_WORD_SCORE,
        DESCRIPTION_SUBSTRING_SCORE,
        DESCRIPTION_NEAR_MISS_SCORE,
    ))
}

/// The `tool_search` result for `query` over `tools`, which `registry` holds, or `None` when
/// nothing matched: the `[Tool discovery]` line per match, then what a call would do now and, for a
/// deferred tool, `deferred_note` ([`deferred_note`]), the top [`TOOL_SEARCH_MAX_RESULTS`] with the
/// rest counted. Beside the text, the deferred tools among the matches shown, for a wire that loads
/// what a search finds.
fn render_search(
    tools: &[Arc<dyn Tool>],
    deferred: &HashSet<String>,
    registry: &RegistryHandle,
    permission: &SharedPermission,
    deferred_note: &str,
    query: &str,
) -> Option<(String, Vec<String>)> {
    let matches = match_tools(tools, query);
    if matches.is_empty() {
        return None;
    }
    let shown = matches.len().min(TOOL_SEARCH_MAX_RESULTS);
    let mut out = format!("Tools matching '{query}':\n");
    let mut matched_deferred = Vec::new();
    for found in matches.iter().take(shown) {
        let name = &found.definition.name;
        if deferred.contains(name) {
            matched_deferred.push(name.clone());
        }
        let required = registry.required_permission_of(name, &*found.tool);
        let summary = meka_base::text::short_description(&found.definition.description);
        let status = callability(registry, name, &*found.tool, permission);
        out.push_str(&format!("- **{name}** (level `{required}`)"));
        if !summary.is_empty() {
            out.push_str(&format!(": {summary}"));
        }
        out.push_str(&format!("\n  {status}"));
        if deferred.contains(name) {
            out.push_str(deferred_note);
        }
        out.push('\n');
    }
    let hidden = matches.len() - shown;
    if hidden > 0 {
        out.push_str(&format!("\n{hidden} more match; narrow the query.\n"));
    }
    Some((out, matched_deferred))
}

/// The loads a scan of the conversation has read so far: the names in load order, and the calls
/// whose result it has not reached, each by its id with the tool it named and the names a
/// `tool_load` asked for.
#[derive(Default)]
struct Loads {
    loaded: Vec<String>,
    seen: HashSet<String>,
    pending: HashMap<String, (String, Vec<String>)>,
}

impl Loads {
    /// Read `message`: a call waits for its result, and a result that did not fail loads what
    /// `loads` reads from it, handed the tool its call named, the names a `tool_load` asked for and
    /// what the result holds.
    fn absorb(
        &mut self,
        message: &Message,
        loads: impl Fn(&str, Vec<String>, &[ToolResultContent]) -> Vec<String>,
    ) {
        for block in &message.content {
            match block {
                ContentBlock::ToolUse {
                    id, name, input, ..
                } => {
                    let asked = if name == LOAD_TOOL_NAME {
                        crate::load_tool_names(input)
                    } else {
                        Vec::new()
                    };
                    self.pending.insert(id.clone(), (name.clone(), asked));
                }
                ContentBlock::ToolResult {
                    tool_use_id,
                    content,
                    is_error,
                    ..
                } => {
                    let (tool, asked) = self.pending.remove(tool_use_id).unwrap_or_default();
                    if *is_error {
                        continue;
                    }
                    for name in loads(&tool, asked, content) {
                        self.note(name);
                    }
                }
                _ => {}
            }
        }
    }

    fn note(&mut self, name: String) {
        if self.seen.insert(name.clone()) {
            self.loaded.push(name);
        }
    }
}

/// The tools a result names by reference.
fn references(content: &[ToolResultContent]) -> impl Iterator<Item = &str> {
    content.iter().filter_map(|item| match item {
        ToolResultContent::ToolReference { tool_name } => Some(tool_name.as_str()),
        _ => None,
    })
}

/// The deferred tools the model has loaded, in load order and de-duplicated, so a resumed
/// conversation builds the array its live turns built rather than one in the registry's order.
/// The only door for this question, and what it reads turns on where `delivery` leaves a loaded
/// schema.
///
/// Under one that appends, the array declares a loaded tool and may only grow, so a load counts
/// wherever the log holds it ([`loaded_in_the_log`]). Under any other the schema is in the
/// window, so a tool counts while the view the model is sent shows its schema in the form the
/// delivery reads: a result that did not fail, holding references the wire turns into
/// definitions ([`DeferredToolDelivery::references_expanded`]) or, where the text a load answers
/// with is the schema, a `tool_load`'s whose text still stands, for the names it asked for. So a
/// load the summary of a compaction replaced is forgotten and one in the rounds kept verbatim
/// still counts, a repair forgets the loads of what it took out (a rewind, a degraded exchange,
/// a stripped reference), and a load recorded in another delivery's form shows nothing here: a
/// reference where the schema is read as text, text or a `tool_load`'s reference where only a
/// search item's result declares. Decided by the kinds of the items a result holds, the call
/// that asked and whether it failed, never by its words.
pub fn loaded_tool_names(
    conversation: &Conversation,
    delivery: DeferredToolDelivery,
) -> Vec<String> {
    if delivery.appends_loaded() {
        return loaded_in_the_log(conversation);
    }
    let mut loads = Loads::default();
    for message in conversation.as_slice() {
        loads.absorb(message, |tool, asked, content| {
            if delivery.loads_as_text_alone() {
                // A preview that stands in for the text, and a reference beside none, show no
                // schema.
                let shows_text = content
                    .iter()
                    .any(|item| matches!(item, ToolResultContent::Text { .. }))
                    && references(content).next().is_none();
                if shows_text { asked } else { Vec::new() }
            } else {
                delivery
                    .references_expanded(tool, content)
                    .into_iter()
                    .map(str::to_string)
                    .collect()
            }
        });
    }
    loads.loaded
}

/// Every load the log of `conversation` holds: a `tool_load` call whose result did not fail, for
/// the names it asked for, and a tool reference in a result that did not fail. What a wire that
/// appends declares, and what a compaction records in its boundary whatever wire serves, since a
/// session moved onto a profile that appends needs every load the log knows.
///
/// A scan of the view cannot see a load whose exchange a compaction has summarized away or a repair
/// has emptied, so this reads the events: it clears the pending uses inside a summarized window,
/// whose results are below the view's logical start, and at a boundary absorbs
/// [`Event::CompactBoundary::loaded_tools_snapshot`].
pub fn loaded_in_the_log(conversation: &Conversation) -> Vec<String> {
    let every_load = |_: &str, asked: Vec<String>, content: &[ToolResultContent]| {
        asked
            .into_iter()
            .chain(references(content).map(str::to_string))
            .collect()
    };
    let mut loads = Loads::default();
    for event in conversation.events() {
        match event {
            Event::Append(message) => loads.absorb(message, every_load),
            // A repair never *un*-loads a tool: the array is a cache prefix that may only grow, and
            // rewinding past a `tool_load` would drop an entry from its middle and re-cache the
            // whole conversation behind it. Pending uses inside the replaced window are dropped the
            // same way a boundary drops them, since their results are gone from the view.
            Event::Repair { messages, .. } => {
                loads.pending.clear();
                for message in messages {
                    loads.absorb(message, every_load);
                }
            }
            // Touches images only; no tool call is added or removed by it.
            Event::Redact { .. } | Event::Unsign | Event::CompactionFailed(_) => {}
            Event::CompactBoundary {
                loaded_tools_snapshot,
                ..
            } => {
                // Pending uses inside the summarized window are gone from the model's view; their
                // would-be results are also gone. Drop them and absorb the snapshot.
                loads.pending.clear();
                // In the snapshot's own order, by name. Continuity with the pre-boundary order
                // isn't needed: compaction rewrites the head of the conversation and re-caches
                // everything anyway. What matters is that every turn *after* the boundary agrees
                // on the order.
                for name in loaded_tools_snapshot {
                    loads.note(name.clone());
                }
            }
        }
    }
    loads.loaded
}

#[cfg(test)]
mod tests;
