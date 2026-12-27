//! The wire-neutral vocabulary every backend speaks: messages and their content blocks, tool
//! definitions, stream events, usage and thinking settings.

use super::*;

/// Normalized account rate-limit usage, as returned by a subscription provider's usage endpoint
/// (Claude OAuth's `/api/oauth/usage`, Codex's `/wham/usage`, Cloud Code's
/// `retrieveUserQuotaSummary`). Provider-agnostic so one renderer serves every backend; providers
/// map their native shapes into [`UsageWindow`]s, and the answer itself rides along for whatever
/// of it the windows do not hold.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AccountUsage {
    /// Rolling rate-limit windows (e.g. the 5-hour session window and the weekly window), in the
    /// order the provider reported them.
    pub windows: Vec<UsageWindow>,
    /// Pay-as-you-go / extra-usage (overage credit) state, when the provider reports it.
    pub extra_usage: Option<ExtraUsage>,
    /// Optional one-line addendum (e.g. the plan name) shown beneath the windows. `None` when the
    /// provider offered nothing extra.
    pub note: Option<String>,
    /// The usage endpoint's answer as the provider returned it. Its shape is the provider's, and
    /// moves when the provider moves it.
    pub provider_response: serde_json::Value,
}

/// What `Modeled` reads of a usage endpoint's answer `body`, and the whole of it, which an
/// [`AccountUsage`] keeps as the provider's response. A body that is not JSON, or that `Modeled`
/// cannot read, is refused as invalid `what` JSON.
pub(crate) fn read_usage_response<Modeled: serde::de::DeserializeOwned>(
    body: &str,
    what: &str,
) -> Result<(Modeled, serde_json::Value)> {
    let invalid =
        |error: serde_json::Error| MekaError::Provider(format!("invalid {what} JSON: {error}"));
    let whole: serde_json::Value = serde_json::from_str(body).map_err(invalid)?;
    let modeled = Modeled::deserialize(&whole).map_err(invalid)?;
    Ok((modeled, whole))
}
/// The shared reasoning-effort policy, applied identically by every provider that exposes an effort
/// knob (Claude `output_config.effort`, OpenAI `reasoning.effort`, Gemini
/// `generation_config.thinking_level`).
///
/// Effort is a request parameter the *provider* owns: leaving the field off is not a degraded
/// setting, it is how you ask for the provider's own default. Meka therefore sends it only when the
/// profile asks for one. A configured value is passed through verbatim (trimmed + lowercased) and
/// is **absolute**: never clamped, never dropped, whatever model it is aimed at; the user owns
/// correctness for their model and endpoint. A blank value (empty or whitespace-only) reads as
/// unset.
///
/// Meka deliberately picks no default of its own. It cannot know what tiers a given endpoint
/// implements (`anthropic-messages` and `openai-chat-completions` reach any compatible server,
/// including local ones serving weights that never had an effort knob), and a tier the backend
/// does not implement is a rejected request rather than a graceful ignore.
pub(crate) fn resolve_effort_level(configured: Option<&str>) -> Option<String> {
    configured
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_ascii_lowercase)
}
/// Add a profile's `parameters` to a request `body`, each as the top-level field it names. An
/// object under a name the body already holds as an object adds the keys that object lacks: the
/// provider's keys beside the ones Meka writes there (`generation_config` on the Interactions API).
///
/// Called by each API-key backend's one body builder, so the request-size budget counts them and a
/// streamed and a whole request both carry them. A field Meka writes was refused at load (see
/// [`meka_base::config::Backend::reserved_request_fields`]); one that reached here anyway is a list
/// out of step with its builder, and Meka's own value stays, since the conversation depends on it.
pub(crate) fn add_parameters(
    body: &mut serde_json::Map<String, serde_json::Value>,
    parameters: &serde_json::Map<String, serde_json::Value>,
) {
    for (field, value) in parameters {
        if let (Some(serde_json::Value::Object(written)), serde_json::Value::Object(keys)) =
            (body.get_mut(field), value)
        {
            for (key, value) in keys {
                debug_assert!(
                    !written.contains_key(key),
                    "`{field}.{key}` is written by Meka and missing from its backend's reserved \
                     fields"
                );
                written.entry(key.clone()).or_insert_with(|| value.clone());
            }
            continue;
        }
        debug_assert!(
            !body.contains_key(field),
            "`{field}` is written by Meka and missing from its backend's reserved fields"
        );
        body.entry(field.clone()).or_insert_with(|| value.clone());
    }
}
/// The parameters each builder test sends: a number and an object, beside Meka's own fields.
#[cfg(test)]
pub(crate) fn parameters_for_test() -> serde_json::Map<String, serde_json::Value> {
    serde_json::Map::from_iter([
        ("temperature".to_string(), serde_json::json!(0.3)),
        (
            "provider".to_string(),
            serde_json::json!({"order": ["deepinfra"]}),
        ),
    ])
}
/// Assert that `body`, built with every switch on and [`parameters_for_test`], writes exactly the
/// fields `backend` reserves and carries the parameters beside them as sent. A field the backend
/// reserves keys inside is compared key by key, as the list names them.
#[cfg(test)]
pub(crate) fn assert_writes_its_reserved_fields(
    backend: meka_base::config::Backend,
    body: &serde_json::Value,
) {
    let parameters = parameters_for_test();
    let fields = body.as_object().expect("a request body is an object");
    let reserved_fields = backend.reserved_request_fields();
    let mut reserved: Vec<String> = reserved_fields
        .iter()
        .map(meka_base::config::ReservedField::path)
        .collect();
    reserved.sort_unstable();
    let shared = |field: &str| {
        reserved_fields
            .iter()
            .any(|reserved| reserved.key.is_some() && reserved.field == field)
    };
    let mut written: Vec<String> = fields
        .iter()
        .filter(|(field, _)| !parameters.contains_key(*field))
        .flat_map(|(field, value)| match value.as_object() {
            Some(keys) if shared(field) => {
                keys.keys().map(|key| format!("{field}.{key}")).collect()
            }
            _ => vec![field.clone()],
        })
        .collect();
    written.sort_unstable();
    assert_eq!(
        written, reserved,
        "{backend} reserves what its builder writes"
    );
    for (field, value) in &parameters {
        assert_eq!(fields.get(field), Some(value), "{backend} sends `{field}`");
    }
}
/// Pay-as-you-go / extra-usage (overage credits) state. Normalized from Anthropic's `extra_usage` +
/// `spend` blocks and Codex's `credits` + `spend_control` blocks; every numeric field is optional
/// because the two providers report different subsets.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ExtraUsage {
    /// Whether extra usage / pay-as-you-go is enabled on the account.
    pub enabled: bool,
    /// Percent of the extra-usage / spend limit consumed (`0.0..=100.0`), if reported.
    pub utilization: Option<f64>,
    /// Amount spent this period, in `currency`, if reported.
    pub used: Option<f64>,
    /// Remaining credit balance, in `currency`, if reported.
    pub balance: Option<f64>,
    /// Currency code (e.g. `"USD"`); `None` when the provider didn't say.
    pub currency: Option<String>,
}
/// A single rolling usage window.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct UsageWindow {
    /// What the provider names the window by, which holds where a label is reworded: Claude's
    /// limit kind, with its scope's key when it has one (`weekly_all`, `weekly_scoped:fable`),
    /// Cloud Code's bucket id (`gemini-weekly`), or the label of a bucket that states none, and
    /// ChatGPT's slot (`primary`).
    pub id: String,
    /// Human label, e.g. `"5-hour (session)"` or `"Weekly"`.
    pub label: String,
    /// Percentage of the window consumed, `0.0..=100.0`.
    pub used_percent: f64,
    /// When the window resets, as a Unix timestamp in seconds. `None` if the provider didn't say.
    pub resets_at: Option<i64>,
}
/// Normalized account identity, from a subscription provider's profile endpoint (Claude OAuth's
/// `/api/oauth/profile` + `/api/oauth/claude_cli/roles`, Codex's `plan_type`). Every field is
/// optional so each backend fills what it can. Serialized as the `identity` block of `meka account
/// whoami --format json`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AccountIdentity {
    pub display_name: Option<String>,
    pub email: Option<String>,
    /// Plan label, e.g. `"claude_max"`, `"pro"`, `"plus"`.
    pub plan: Option<String>,
    /// Rate-limit tier, e.g. `"default_claude_max_20x"`.
    pub tier: Option<String>,
    pub subscription_status: Option<String>,
    pub organization: Option<String>,
    /// Organization role, e.g. `"admin"`.
    pub role: Option<String>,
}
/// Normalized historical usage, from a provider's stats endpoint (Codex's `/wham/profiles/me`,
/// Claude's `/api/organization/claude_code_first_token_date`). Fields are optional because the
/// providers report very different amounts: Codex is rich (lifetime/daily/streaks), Claude offers
/// only a first-used date.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct UsageStats {
    pub lifetime_tokens: Option<i64>,
    pub peak_daily_tokens: Option<i64>,
    pub current_streak_days: Option<i64>,
    pub longest_streak_days: Option<i64>,
    /// When the account first used the tool (RFC 3339 or `YYYY-MM-DD`), if known.
    pub first_used: Option<String>,
    /// Per-day token counts, in the order the provider returned them.
    pub daily: Vec<DailyUsage>,
}
/// One day's token count in [`UsageStats::daily`].
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DailyUsage {
    pub date: String,
    pub tokens: i64,
}
/// Name of the tool that loads a deferred tool's schema. Calls to it are scanned out of the
/// conversation to compute the per-turn active tool set; see
/// `meka_tools::load_tool::loaded_tool_names`.
pub const LOAD_TOOL_NAME: &str = "tool_load";
/// Name of the tool that searches the registry by keyword, `tool_load`'s sibling. Also what a
/// call of a wire's own search item is recorded as, so one dispatch door serves both.
pub const SEARCH_TOOL_NAME: &str = "tool_search";

/// How a wire carries the tools a request defers.
///
/// What the model sees of a deferred tool is the same under all four: a catalog entry until it
/// loads the tool, the schema afterwards. What differs is where the schema travels, which decides
/// whether a load rewrites the cached prefix. Each question a site asks of a delivery has one
/// method below; only a wire building its own encoding names a variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeferredToolDelivery {
    /// A loaded tool joins the `tools` array on the next request, which moves everything cached
    /// behind the array. The one shape every endpoint takes.
    Appended,
    /// Every deferred tool is declared from the first request with `defer_loading`, and a load
    /// answers with `tool_reference` blocks the endpoint expands where they sit, so the array
    /// never changes. Anthropic's endpoints.
    Referenced,
    /// The endpoint's own search item with client execution both finds and loads, answered with
    /// the definitions of the tools it loads, so the array never changes; `tool_search` is
    /// declared as that item, and `tool_load` has no use. OpenAI's Responses endpoints, which
    /// also take every deferred tool declared with `defer_loading`, and Google's Interactions
    /// API, which takes none declared.
    Searched,
    /// No schema travels in the array or in a reference: a load answers with the schema as text,
    /// and the model calls the tool through `tool_call`, an ordinary function on every wire, so
    /// the array never changes on any endpoint.
    Indirect,
}

impl DeferredToolDelivery {
    /// What a profile's `deferred_tools` asks of a wire whose own mechanism delivers as `native`:
    /// the one mapping every backend makes.
    pub(crate) const fn of(setting: meka_base::config::DeferredTools, native: Self) -> Self {
        match setting {
            meka_base::config::DeferredTools::Native => native,
            meka_base::config::DeferredTools::Append => Self::Appended,
            meka_base::config::DeferredTools::Indirect => Self::Indirect,
        }
    }

    /// Whether a loaded tool joins the `tools` array on the next request.
    pub const fn appends_loaded(self) -> bool {
        matches!(self, Self::Appended)
    }

    /// Whether a load answers with references the wire turns into definitions, rather than with
    /// the schema as text.
    pub const fn loads_by_reference(self) -> bool {
        matches!(self, Self::Referenced | Self::Searched)
    }

    /// Whether the wire is handed every deferred tool beside the active ones. A reference is
    /// turned into a definition from them, so these are the wires a load answers by reference.
    pub const fn takes_deferred_tools(self) -> bool {
        self.loads_by_reference()
    }

    /// Whether a loaded tool's schema costs the window something the conversation's own text
    /// does not count: its entry in the array, or the definition a reference stands for. A
    /// schema loaded as text beside an unchanged array is counted where it sits.
    pub const fn prices_loaded_schemas(self) -> bool {
        self.appends_loaded() || self.loads_by_reference()
    }

    /// Whether the wire loads a deferred tool through its own search item, named by exact name,
    /// rather than through `tool_load`.
    pub const fn loads_by_search(self) -> bool {
        matches!(self, Self::Searched)
    }

    /// Whether a wire with a search item of its own declares the tool `name` as that item, and
    /// reads a call of it and its result as the item's: `tool_search`, where the item loads.
    pub(crate) fn is_search_item(self, name: &str) -> bool {
        self.loads_by_search() && name == SEARCH_TOOL_NAME
    }

    /// How a model whose tools are the ones `holds` names loads a deferred tool by its exact name,
    /// or `None` where it has no tool that loads one. `tool_load` does wherever the wire's own
    /// search item does not do its job. Where a load is answered by reference a `tool_search` loads
    /// what it finds, so there it stands in for a `tool_load` the model does not have.
    pub fn loads_with(self, holds: impl Fn(&str) -> bool) -> Option<Loader> {
        let loaders: &[Loader] = match self {
            Self::Appended | Self::Indirect => &[Loader::Load],
            Self::Referenced => &[Loader::Load, Loader::SearchByQuery],
            Self::Searched => &[Loader::SearchByNames],
        };
        loaders.iter().copied().find(|loader| holds(loader.tool()))
    }

    /// Whether the text a load answers with is the only place the model is shown the schema: no
    /// request declares a loaded tool and no reference stands for it, so a load holds while that
    /// text stands whole in the window.
    pub const fn loads_as_text_alone(self) -> bool {
        matches!(self, Self::Indirect)
    }

    /// The tools `content` loads by reference, `content` being what a call of `tool` was answered
    /// with: those it references where the wire turns a reference into the tool's definition.
    /// Anthropic's endpoints expand a result made of references alone, whichever tool answered, and
    /// take one mixed with anything else as the names in text; a wire with a search item of its own
    /// declares from a result of that item, whatever else the result holds; no other delivery reads
    /// a reference. What counts as loaded is read from here, and so is what each of those encoders
    /// sends, Anthropic's through [`holds_references_alone`].
    pub fn references_expanded<'a>(
        self,
        tool: &str,
        content: &'a [meka_base::conversation::ToolResultContent],
    ) -> Vec<&'a str> {
        use meka_base::conversation::ToolResultContent;
        let reference = |item: &'a ToolResultContent| match item {
            ToolResultContent::ToolReference { tool_name } => Some(tool_name.as_str()),
            _ => None,
        };
        let expands = match self {
            Self::Referenced => holds_references_alone(content),
            Self::Searched => self.is_search_item(tool),
            Self::Appended | Self::Indirect => false,
        };
        if expands {
            content.iter().filter_map(reference).collect()
        } else {
            Vec::new()
        }
    }

    /// Whether a loaded tool is called through `tool_call` rather than by its own name.
    pub const fn calls_indirectly(self) -> bool {
        matches!(self, Self::Indirect)
    }
}

/// How the model loads a deferred tool by its exact name; see
/// [`DeferredToolDelivery::loads_with`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Loader {
    /// `tool_load`, with the name in `name`.
    Load,
    /// `tool_search` as the wire's own search item, with the name in `names`.
    SearchByNames,
    /// `tool_search` where it loads what it finds, with the name in `query`.
    SearchByQuery,
}

impl Loader {
    /// The tool that loads.
    pub const fn tool(self) -> &'static str {
        match self {
            Self::Load => LOAD_TOOL_NAME,
            Self::SearchByNames | Self::SearchByQuery => SEARCH_TOOL_NAME,
        }
    }

    /// The argument of [`Self::tool`] the name goes in.
    pub const fn argument(self) -> &'static str {
        match self {
            Self::Load => "name",
            Self::SearchByNames => "names",
            Self::SearchByQuery => "query",
        }
    }
}

/// Whether a result holds tool references and nothing else, the one form in which Anthropic's
/// endpoints take a reference.
pub(crate) fn holds_references_alone(
    content: &[meka_base::conversation::ToolResultContent],
) -> bool {
    !content.is_empty()
        && content.iter().all(|item| {
            matches!(
                item,
                meka_base::conversation::ToolResultContent::ToolReference { .. }
            )
        })
}

/// A tool as every backend advertises it to the model: name, description and JSON schema.
#[derive(Debug, Clone, Serialize, Default)]
pub struct ToolDefinition {
    pub name: String,
    pub description: String,
    pub parameters: serde_json::Value,
    /// Human-readable title for the tool, optionally set by MCP servers. Providers may render this
    /// in UIs instead of the machine name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// MCP `tool.annotations`: hints such as `readOnlyHint`, `destructiveHint`, `openWorldHint`.
    /// Passed through verbatim as JSON; providers that don't recognize the field ignore it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub annotations: Option<serde_json::Value>,
    /// MCP `tool.meta` payload, forwarded verbatim so permission heuristics and audit logs can
    /// access it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub meta: Option<serde_json::Value>,
}
#[cfg(any(test, feature = "testing"))]
impl ToolDefinition {
    /// Test-only convenience constructor. Production code builds `ToolDefinition` as a struct
    /// literal and explicitly sets the MCP-specific `title`/`annotations`/`meta` fields; this
    /// helper just keeps test fixtures terse.
    pub fn new(
        name: impl Into<String>,
        description: impl Into<String>,
        parameters: serde_json::Value,
    ) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
            parameters,
            title: None,
            annotations: None,
            meta: None,
        }
    }
}
#[derive(Debug, Clone)]
pub enum StreamEvent {
    /// The part events that follow are of the part at this place in the reply, until the next
    /// `Place`: a Claude block's `index` or a Responses item's `output_index`, which number parts a
    /// stream may open before an earlier one ends, or the place Meka gives a part where the wire
    /// numbers none. A stream that sends none has every part at place 0. Parts are laid out by
    /// place, and parts at one place in the order they arrive.
    Place(u64),
    TextDelta(String),
    /// The end of one part of the reply's text as the provider returned it (a Claude text block, a
    /// Responses message item), with every field the provider put on it beyond its text. The text
    /// since the last part is one block, so two parts never merge.
    TextEnd {
        provider_fields: Option<meka_base::conversation::ProviderFields>,
    },
    /// Words the model returned in the field its provider keeps for declining (OpenAI's
    /// `refusal`), streamed like text.
    RefusalDelta(String),
    /// The words that follow are the content part numbered so of the output item in progress, a
    /// block of their own: a Responses message item's `output_text` or `refusal` part. The item's
    /// `TextEnd` ends every part it marked, each with the fields its own part holds.
    ContentPart(u64),
    /// Something the provider returned that Meka reads no block from, verbatim: an output item of
    /// a type Meka does not know, or a reply in a shape its protocol does not define.
    Unrecognized(serde_json::Value),
    /// Reasoning text, which goes on the part in progress, opening one of reasoning when none is.
    ThinkingDelta(String),
    /// A new part of the thinking block in progress begins, of `kind`: a Responses item's next
    /// summary part, or its reasoning after its summary. `number` is its place among its item's
    /// parts of its kind where the wire numbers them (a Responses `summary_index` or
    /// `content_index`), by which the block orders them however they arrived.
    ThinkingPart {
        kind: meka_base::conversation::ReasoningKind,
        number: Option<u64>,
    },
    /// The model has entered a thinking block, carrying the server's estimate of the thinking
    /// tokens the block has spent so far, a running total, when it offers one (`None` at the start
    /// of the block, before any estimate has arrived).
    ///
    /// Separate from [`Self::ThinkingDelta`] because thinking can be *silent*: under Claude's
    /// `redact-thinking` beta or display updates every delta carries an empty string, so a UI
    /// driven by deltas alone shows nothing at all for the whole reasoning phase. This event is
    /// the liveness signal, and the estimate is what distinguishes "still working" from
    /// "wedged".
    ThinkingProgress {
        estimated_tokens: Option<u64>,
    },
    ThinkingComplete {
        /// Whatever the provider gave to carry this reasoning forward, in its own shape. Passed
        /// through to [`ContentBlock::Thinking`] untouched.
        opaque: Option<OpaqueReasoning>,
        /// The part's fields nothing else holds.
        provider_fields: Option<meka_base::conversation::ProviderFields>,
    },
    /// A complete `redacted_thinking` block (the `redact-thinking` beta), when it ends: `data` is
    /// opaque and arrives whole when the block opens, and what streams inside it is progress.
    RedactedThinking {
        data: String,
        /// The part's fields nothing else holds.
        provider_fields: Option<meka_base::conversation::ProviderFields>,
    },
    ToolUseStart {
        id: String,
        name: String,
    },
    /// A piece of the arguments of the call in progress, as it streamed.
    ToolArgumentsDelta(String),
    /// The end of the call in progress, with the arguments it ran on.
    ToolUseEnd {
        id: String,
        name: String,
        input: serde_json::Value,
        /// Every field the provider put on the call beyond its id, name and arguments.
        provider_fields: Option<meka_base::conversation::ProviderFields>,
    },
    /// Emitted in lieu of `ToolUseEnd` when the accumulated tool-call arguments are not a JSON
    /// object. The agent layer must not execute the tool; it surfaces the error back to the model
    /// as a `ToolResult { is_error: true }` instead.
    ToolCallRefused {
        id: String,
        name: String,
        unparsed: meka_base::conversation::UnparsedArguments,
        provider_fields: Option<meka_base::conversation::ProviderFields>,
    },
    MessageEnd {
        stop: Stop,
    },
    /// The model the response names, as it names it.
    Model(String),
    /// The message's own fields nothing else holds, as its protocol folds them; the latest
    /// statement stands.
    MessageFields(meka_base::conversation::ProviderFields),
    /// The response's own fields nothing else holds, as its protocol folds them; the latest
    /// statement stands, so a reply cut short keeps what was known when it was cut.
    ResponseFields(meka_base::conversation::ProviderFields),
    /// The reply's usage as it stands, whole: a wire that states it in pieces (Claude's
    /// `message_start` and each `message_delta`) folds them as its protocol does before it tells
    /// it, so the latest statement stands.
    Usage(TokenUsage),
    /// User-visible advisory from the provider layer (e.g. "redacted N old images to fit the
    /// 32 MiB request limit"). The agent translates this into
    /// [`meka_base::ports::EngineEvent::Notice`] so every host renders it consistently.
    /// Distinct from `Error`: the request itself is proceeding successfully; the notice
    /// describes a side-effect the user should know about.
    Notice(Notice),
    Error(String),
}
/// One completion, as every backend receives it: the prompt, the conversation and the tools on
/// offer, under the profile's thinking setting, which no request overrides. Borrowed, because the
/// redact-and-retry loop re-invokes a body builder over a substituted message slice and nothing
/// else changes.
#[derive(Clone, Debug)]
pub struct CompletionRequest<'a> {
    pub system_prompt: &'a str,
    pub messages: &'a [Message],
    pub tools: &'a [ToolDefinition],
    /// The deferred tools, for a wire a load answers by reference: what it declares beside `tools`
    /// with `defer_loading`, or answers a load from. Empty under every other delivery, and on
    /// every request that carries no deferred tool.
    pub deferred_tools: &'a [ToolDefinition],
    /// Who the request is for; see [`crate::Attribution`].
    pub attribution: crate::Attribution,
    /// Whether [`crate::Provider::complete`] sends the request as a stream and folds
    /// it, as a session that streams asks, rather than asking for a whole reply. Read by the
    /// `complete` of `openai-chat-completions`, the one wire with a whole-reply request of its
    /// own; a wire with one request shape ignores it, and [`crate::Provider::stream`]
    /// always streams. Off by default.
    pub streaming: bool,
}

impl<'a> CompletionRequest<'a> {
    pub fn new(
        system_prompt: &'a str,
        messages: &'a [Message],
        tools: &'a [ToolDefinition],
    ) -> Self {
        Self {
            system_prompt,
            messages,
            tools,
            deferred_tools: &[],
            attribution: crate::Attribution::default(),
            streaming: false,
        }
    }

    /// Hand over `deferred_tools` beside the tools, for a wire a load answers by reference.
    pub fn with_deferred_tools(mut self, deferred_tools: &'a [ToolDefinition]) -> Self {
        self.deferred_tools = deferred_tools;
        self
    }

    /// Say who the request is for.
    pub fn attributed(mut self, attribution: crate::Attribution) -> Self {
        self.attribution = attribution;
        self
    }

    /// Say whether `complete` sends the request as a stream; see [`Self::streaming`].
    pub fn streaming(mut self, streaming: bool) -> Self {
        self.streaming = streaming;
        self
    }
}
