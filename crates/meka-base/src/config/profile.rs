//! Accounts and profiles: [`Backend`], the vocabulary an account's `backend` names;
//! [`AccountConfig`] and [`ProfileConfig`] as `config.toml` writes them and [`ProfileSettings`] as
//! a run reads a profile through its account; and which profile a run selects when several are
//! configured.

use serde::Deserialize;

use super::*;

/// The driver an account's `backend` names.
///
/// One vocabulary for every reader: profile resolution, the provider builder, the `account add`
/// prompts and `/status` all match on this rather than on the string, so a backend added here is a
/// compile error at every site that has to know about it rather than a name that falls through a
/// catch-all at runtime.
///
/// An API-key backend is named for the protocol it speaks, because `base_url` decides the endpoint
/// and the same protocol is served by many vendors. A subscription backend is named for the
/// product, because the endpoint is fixed and what the account holds is a billing relationship.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Backend {
    /// Anthropic's Messages API, billed to an API key.
    AnthropicMessages,
    /// OpenAI's Responses API against `chatgpt.com`, billed to a ChatGPT subscription.
    ChatGptSubscription,
    /// Anthropic's Messages API, billed to a Claude subscription.
    ClaudeSubscription,
    /// Google's Interactions API, billed to an API key.
    GeminiInteractions,
    /// Google's `generateContent` against Cloud Code, billed to a Google AI subscription.
    GoogleAiSubscription,
    /// An OpenAI-compatible Chat Completions endpoint, billed to an API key.
    OpenAiChatCompletions,
    /// An OpenAI-compatible Responses endpoint, billed to an API key.
    OpenAiResponses,
}

/// The context window Meka assumes when a profile doesn't state one.
///
/// Meka does not look this up, probe for it, or cache it. The window is a local budgeting number
/// (it drives compaction timing, the keep-budget and the `/status` gauge, and is never sent on the
/// wire), so a wrong value cannot fail a request, and the user can state the real one via
/// `[profiles.<name>].context_window`.
///
/// 1M is right for the current flagships on every vendor and too generous for the smaller and older
/// models. That direction is deliberate but not free: planned compaction never fires when the real
/// window is smaller, so those turns hit the provider's own limit and recover through the
/// `ContextOverflow` compact-and-retry path instead, paying one rejected round trip each time. The
/// opposite default would make the common case compact at a fraction of its real window, which is
/// worse every day rather than occasionally.
pub const DEFAULT_CONTEXT_WINDOW: u64 = 1_000_000;

/// The request body ceiling the Anthropic wires apply when the profile states no
/// `max_request_bytes`: the Messages API's documented 32 MiB less ~2 MiB held back for headers,
/// URL, attestation patches and serialization slack. Bodies above it have their oldest images
/// redacted before they are posted. The OpenAI and Google wires apply none, since their endpoints'
/// caps are the endpoints' own facts; [`Backend::default_max_request_bytes`] says which is which.
pub const ANTHROPIC_MAX_REQUEST_BYTES: usize = 30 * crate::text::MIB;
/// One named account from `[accounts.<name>]`: where a request goes and who Meka is when it
/// arrives. Holds only non-secret settings; the credential (API key or OAuth bundle) is stored in
/// the DB keyed by the account name and is acquired via `meka account add` / `login`.
///
/// **Field order is canonical and load-bearing**, and every surface that lists these keys repeats
/// it: [`ACCOUNT_KEY_ORDER`], `upsert_account_document`, the `account add` flags, and the
/// `config.toml` reference. Widest reach first, ending with the narrowest: `backend` leads and
/// `device_id` closes as the one key Meka writes rather than the user.
///
/// The division from [`ProfileConfig`] is the one "Whose fact is it" draws, which is why a new
/// field has an obvious home: would two models on one account state it differently? Then it
/// belongs on the profile. Would two accounts on one endpoint? Here.
#[derive(Debug, Deserialize, Default, Clone)]
#[serde(deny_unknown_fields)]
pub struct AccountConfig {
    /// The name of a [`Backend`]. Kept as written so a typo is reported against the account that
    /// carries it, by [`resolve_profile`], rather than failing the whole file.
    pub backend: String,
    pub base_url: Option<String>,
    pub oauth_token_url: Option<String>,
    /// OAuth client id override (advanced; the subscription backends).
    pub client_id: Option<String>,
    /// Whether the endpoint takes the `interleaved-thinking` beta, which `anthropic-messages`
    /// sends whenever thinking is on. Unset is `true`, the direct API's answer; an endpoint
    /// that refuses the header sets it `false`. The other backends never read it.
    pub interleaved_thinking: Option<bool>,
    /// `openai-responses` only: whether the endpoint takes `prompt_cache_key`, OpenAI's hint for
    /// routing a conversation's requests to one prompt cache. Unset is `true`, OpenAI's own API;
    /// an endpoint that rejects the field sets it `false`.
    pub prompt_cache_key: Option<bool>,
    /// `openai-chat-completions` only: whether a streamed request asks for its usage with
    /// `stream_options.include_usage`, without which OpenAI's own API reports none. Unset is
    /// `true`; an endpoint that rejects the field sets it `false`, and its usage then reads zero
    /// unless it reports it unasked.
    pub stream_usage: Option<bool>,
    /// The longest tool name the endpoint takes, in bytes, on the four backends whose endpoint the
    /// user names. Unset is the wire's own limit as its owner documents it
    /// ([`crate::config::Backend::max_tool_name_bytes`]); a gateway holding names to less states
    /// what it holds them to, and a longer name is cut to it.
    #[serde(default, deserialize_with = "deserialize_tool_name_bytes")]
    pub max_tool_name_bytes: Option<usize>,
    pub device_id: Option<String>,
}

/// An account's `max_tool_name_bytes`, refused below what a cut name needs.
fn deserialize_tool_name_bytes<'de, D>(deserializer: D) -> Result<Option<usize>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::{Deserialize, de::Error};
    Option::<usize>::deserialize(deserializer)?
        .map(|bytes| crate::config::check_tool_name_bytes(bytes).map_err(D::Error::custom))
        .transpose()
}
/// One named profile from `[profiles.<name>]`: which account it bills, and what Meka asks that
/// account's endpoint for and how.
///
/// **Field order is canonical and load-bearing**, and every surface that lists these keys repeats
/// it: [`ProfileSettings`], [`resolve_profile`], `ProfileTuning`, `upsert_profile_document`,
/// `SETTABLE_PROFILE_KEYS`, the `profile add` flags, and the `config.toml` reference. `account`
/// leads, then `model`, then `fallbacks` as the one key that names another profile, then every
/// model-tied knob by how many backends read it: the keys every backend reads first, down to the
/// keys of one backend, Anthropic's ahead of OpenAI's and each API-key backend's ahead of its
/// subscription's. `parameters` is last whatever its count, because its usual spelling, a table of
/// its own, can only follow the profile's own keys.
#[derive(Debug, Deserialize, Default, Clone)]
#[serde(deny_unknown_fields)]
pub struct ProfileConfig {
    /// The name of an [`AccountConfig`]. Kept as written so a profile naming a missing account is
    /// reported against the profile, by [`account_for`], rather than failing the whole file.
    pub account: String,
    pub model: Option<String>,
    /// Profiles to serve a turn from when this one cannot, in order: its upstream still failing
    /// once the retry budget is spent, or rejecting the request for quota or billing. Each is a
    /// whole other profile, so no field of this one is ever overridden. The session's row keeps
    /// naming this profile; the turn that fell back records which one served it.
    #[serde(default)]
    pub fallbacks: Vec<String>,
    /// The model's context window (total tokens it can hold), used for the context gauge and
    /// auto-compaction. Falls back to `[session].context_window`, then to
    /// [`DEFAULT_CONTEXT_WINDOW`]. Meka never infers this from the model name or
    /// asks the provider for it, so this is where a model smaller than the default gets stated.
    pub context_window: Option<u64>,
    /// Override the per-request output (completion) token cap. When unset, each backend keeps its
    /// built-in default. On Claude the value must exceed the thinking budget.
    pub max_output_tokens: Option<u64>,
    /// Largest request body, in bytes, before the oldest tool-result images are redacted to fit.
    /// Anthropic's endpoint caps at 32 MiB and the Anthropic backends default to 30 MiB, but an
    /// `anthropic-messages` account reaches whatever `base_url` names, whose cap is its own fact.
    pub max_request_bytes: Option<u64>,
    /// The reasoning-effort knob for every backend that has a field for one: Claude's
    /// `output_config.effort`, OpenAI's `reasoning.effort` and Gemini's
    /// `generation_config.thinking_level`; a `google-ai-subscription` model id carries its tier
    /// instead. Passed through verbatim (trimmed and lowercased); when unset the field is omitted
    /// entirely, which is how Meka asks for the provider's own default. Meka picks no tier of its
    /// own; see `meka_provider::resolve_effort_level`.
    pub effort: Option<String>,
    /// Whether this profile's model accepts image input. Defaults to `true`; set `false` to stop
    /// ACP from advertising / accepting images for a text-only model.
    pub vision: Option<bool>,
    /// How the wire carries deferred tools, `native`, `append` or `indirect`; see
    /// [`crate::config::DeferredTools`]. Unset takes the endpoint's answer: `native` on the Claude
    /// and ChatGPT subscriptions and on `anthropic-messages`, `openai-responses` and
    /// `gemini-interactions` with no `base_url`, `append` otherwise.
    pub deferred_tools: Option<crate::config::DeferredTools>,
    /// Claude-only: how this profile encodes extended thinking, `adaptive`, `budgeted`, or `off`.
    /// Defaults to `adaptive`. The right value depends on the model *and* on what the endpoint
    /// implements, which Meka can't infer, so it is stated rather than guessed; a profile that
    /// later changes `model` is the user's to keep correct.
    pub thinking: Option<crate::config::ThinkingMode>,
    /// How many tokens `thinking = "budgeted"` asks the model to spend reasoning. Falls back to
    /// `[thinking].budget`, then to [`DEFAULT_THINKING_BUDGET_TOKENS`]. Ignored by the other two
    /// modes, which send no budget at all.
    ///
    /// Per profile because it is a parameter of `thinking`, and `thinking` is per profile: a
    /// process-wide value would have [`validate_max_output_tokens`] refuse a profile over a number
    /// it did not state, and tell the user to lower a global every other profile is also budgeting
    /// against.
    pub thinking_budget: Option<u64>,
    /// `anthropic-messages` only: whether the request carries the moving `cache_control`
    /// breakpoint. Defaults to `true`, which is what Anthropic's own API needs to cache the prefix
    /// incrementally. What an endpoint does with the breakpoint is the endpoint's fact, which Meka
    /// cannot know from `base_url`, and it varies by model on a gateway: one that turns it into a
    /// full explicit cache of the prompt bills a write on every turn, and such a profile sets it
    /// `false` to leave the endpoint's own implicit caching to work.
    pub cache_control: Option<bool>,
    /// `claude-subscription` only: how the model's thinking is presented, one of Claude Code's
    /// three display modes. Defaults to `summarized`; see [`crate::config::ThinkingDisplay`].
    pub thinking_display: Option<crate::config::ThinkingDisplay>,
    /// `openai-responses` only: whether a request asks for the model's reasoning sealed, with
    /// `include: ["reasoning.encrypted_content"]`, and sends it back on the turn's later requests
    /// so the model reasons on from where it was. Defaults to `true`, what OpenAI's own API
    /// carries for a reasoning model; a model or endpoint that rejects the field sets it `false`.
    pub encrypted_reasoning: Option<bool>,
    /// `openai-responses` and `gemini-interactions` only: whether a request asks for the digest of
    /// the model's reasoning Meka shows as its thinking, as `reasoning.summary: "auto"` on the
    /// first and `generation_config.thinking_summaries: "auto"` on the second. Defaults to `true`;
    /// a model or endpoint that rejects the field sets it `false`.
    pub reasoning_summary: Option<bool>,
    /// `chatgpt-subscription` only: the cyber access program a request asks for, sent as
    /// `access_programs.cyber` the way Codex sends it under `/daybreak`. A value of OpenAI's
    /// (`standard`, `daybreak_blue`, `daybreak_red`), trimmed and otherwise sent as written: which
    /// programs a model offers an account is the server's to say, and it rejects one the model
    /// does not. Unset sends nothing, which leaves the program to the server.
    pub cyber_access_program: Option<String>,
    /// Request body fields Meka sends as written and never reads, spelled as the provider
    /// documents them: `temperature`, `top_p`, a server's own extensions. Each is one top-level
    /// field, and one Meka writes itself is refused, as is a key Meka writes inside one, so
    /// nothing overrides anything; see [`request_parameters`]. Read by the API-key backends alone,
    /// since a subscription's request copies an official client's.
    pub parameters: Option<toml::Table>,
}
/// A string setting as a profile states it: a blank value states nothing, which is how resolution
/// reads one, how an edit removes the key, and how an add writes none.
pub fn stated_text(value: Option<&str>) -> Option<&str> {
    value.filter(|text| !text.trim().is_empty())
}

impl ProfileConfig {
    /// The keys after `account` and `model` this profile states a value for, in the file's order. A
    /// blank string and an empty `parameters` table state nothing.
    pub(crate) fn stated_keys(&self) -> Vec<&'static str> {
        [
            ("fallbacks", !self.fallbacks.is_empty()),
            ("context_window", self.context_window.is_some()),
            ("max_output_tokens", self.max_output_tokens.is_some()),
            ("max_request_bytes", self.max_request_bytes.is_some()),
            ("effort", stated_text(self.effort.as_deref()).is_some()),
            ("vision", self.vision.is_some()),
            ("deferred_tools", self.deferred_tools.is_some()),
            ("thinking", self.thinking.is_some()),
            ("thinking_budget", self.thinking_budget.is_some()),
            ("cache_control", self.cache_control.is_some()),
            ("thinking_display", self.thinking_display.is_some()),
            ("encrypted_reasoning", self.encrypted_reasoning.is_some()),
            ("reasoning_summary", self.reasoning_summary.is_some()),
            (
                "cyber_access_program",
                stated_text(self.cyber_access_program.as_deref()).is_some(),
            ),
            (
                "parameters",
                self.parameters
                    .as_ref()
                    .is_some_and(|fields| !fields.is_empty()),
            ),
        ]
        .into_iter()
        .filter_map(|(key, stated)| stated.then_some(key))
        .collect()
    }
}
/// [`AccountConfig`]'s field order, as the key names a `config.toml` account table carries.
pub(crate) const ACCOUNT_KEY_ORDER: &[&str] = &[
    "backend",
    "base_url",
    "oauth_token_url",
    "client_id",
    "interleaved_thinking",
    "prompt_cache_key",
    "stream_usage",
    "max_tool_name_bytes",
    "device_id",
];
/// [`ProfileConfig`]'s field order, as the key names a `config.toml` profile table carries.
///
/// The list exists because the order is *enforced* rather than merely produced: every writer runs
/// [`sort_profile_keys`] before saving, so a profile Meka has touched is in this order however it
/// got there, written whole by `profile add` or edited one key at a time by `profile set`.
pub const PROFILE_KEY_ORDER: &[&str] = &[
    "account",
    "model",
    "fallbacks",
    "context_window",
    "max_output_tokens",
    "max_request_bytes",
    "effort",
    "vision",
    "deferred_tools",
    "thinking",
    "thinking_budget",
    "cache_control",
    "thinking_display",
    "encrypted_reasoning",
    "reasoning_summary",
    "cyber_access_program",
    "parameters",
];
/// Put one table's keys into `order`.
///
/// Comments ride along, because `toml_edit` hangs them off the key they belong to: whole-line
/// comments and blank lines above a key live in its `leaf_decor`, and a trailing `# note` lives in
/// the value's decor. Moving the entry moves both, which is what makes sorting safe on a file a
/// user has annotated.
///
/// A key the current build does not model sorts last, alphabetically among its peers, rather than
/// wherever the sort happened to leave it. `deny_unknown_fields` means such a key cannot survive a
/// load, so this only decides what an unreachable case looks like; but "unreachable" and
/// "arbitrary" are different, and the second one produces a diff that changes between runs.
///
/// Takes a [`toml_edit::Item`] rather than a `TableLike`, which is the shape every caller has,
/// because only the concrete types carry a comparator-taking sort and their comparators differ
/// (`Table` compares `Item`s, `InlineTable` compares `Value`s). Both are reachable: a table is
/// ordinarily its own section, but `profiles` written as one inline table is a shape a
/// hand-edited file can take.
fn sort_keys(item: &mut toml_edit::Item, order: &[&str]) {
    let rank = |key: &str| -> (usize, String) {
        let position = order
            .iter()
            .position(|known| *known == key)
            .unwrap_or(order.len());
        (position, key.to_string())
    };
    if let Some(table) = item.as_table_mut() {
        table.sort_values_by(|left, _, right, _| rank(left.get()).cmp(&rank(right.get())));
    } else if let Some(inline) = item.as_inline_table_mut() {
        inline.sort_values_by(|left, _, right, _| rank(left.get()).cmp(&rank(right.get())));
    }
}
/// Put one account table's keys into [`ACCOUNT_KEY_ORDER`].
pub fn sort_account_keys(account: &mut toml_edit::Item) {
    sort_keys(account, ACCOUNT_KEY_ORDER);
}
/// Put one profile table's keys into [`PROFILE_KEY_ORDER`].
///
/// `parameters` is lifted out first and put back last, where the order puts it: its fields are the
/// provider's, in the order the user wrote them, and `toml_edit` sorts inside a dotted table with
/// the same ranking, which would move a field named like a profile key ahead of the rest.
pub fn sort_profile_keys(profile: &mut toml_edit::Item) {
    let parameters = match profile {
        toml_edit::Item::Table(table) => table.remove_entry("parameters"),
        toml_edit::Item::Value(toml_edit::Value::InlineTable(table)) => table
            .remove_entry("parameters")
            .map(|(key, value)| (key, toml_edit::Item::Value(value))),
        _ => None,
    };
    sort_keys(profile, PROFILE_KEY_ORDER);
    let Some((key, parameters)) = parameters else {
        return;
    };
    match (profile, parameters) {
        (toml_edit::Item::Table(table), parameters) => {
            table.insert_formatted(&key, parameters);
        }
        (
            toml_edit::Item::Value(toml_edit::Value::InlineTable(table)),
            toml_edit::Item::Value(parameters),
        ) => {
            table.insert_formatted(&key, parameters);
        }
        _ => {}
    }
}
/// One profile resolved through its account into everything needed to build a provider for it.
///
/// This exists because a provider is a property of a session, not of the process. A session names
/// the profile it runs with, so any given turn may need one that is not the configured default:
/// resolution has to be callable per profile name rather than once at startup.
///
/// `context_window` and `vision` ride along despite not reaching
/// `meka_provider::ProviderBuilder`: both are stated per profile, so a session that switches
/// profile has to re-derive them or it keeps gauging its context against the window of a model it
/// is no longer talking to.
#[derive(Debug, Clone)]
pub struct ProfileSettings {
    /// The account the profile bills, which is the row its credential is stored under.
    pub account: String,
    pub backend: Backend,
    pub base_url: Option<String>,
    pub oauth_token_url: Option<String>,
    pub client_id: Option<String>,
    /// See [`AccountConfig::interleaved_thinking`]; resolved to the default here.
    pub interleaved_thinking: bool,
    pub device_id: String,
    pub model: Option<String>,
    /// See [`ProfileConfig::fallbacks`].
    pub fallbacks: Vec<String>,
    pub context_window: Option<u64>,
    pub max_output_tokens: Option<u64>,
    /// See [`ProfileConfig::max_request_bytes`]; `None` leaves the backend's default.
    pub max_request_bytes: Option<usize>,
    pub effort: Option<String>,
    pub vision: bool,
    /// See [`ProfileConfig::deferred_tools`]; resolved to the endpoint's default here.
    pub deferred_tools: crate::config::DeferredTools,
    pub thinking: crate::config::ThinkingMode,
    /// Resolved with the default already applied, unlike [`Self::context_window`]. No caller needs
    /// to tell "unset" from "16000": the budget is only ever sent as a number, whereas an absent
    /// window is what `meka_provider::profile_context_window` reports rather than dividing by
    /// a figure Meka has no reason to believe.
    pub thinking_budget: u64,
    /// See [`ProfileConfig::cache_control`]; resolved to the default here.
    pub cache_control: bool,
    pub thinking_display: crate::config::ThinkingDisplay,
    /// See [`ProfileConfig::encrypted_reasoning`]; resolved to the default here.
    pub encrypted_reasoning: bool,
    /// See [`ProfileConfig::reasoning_summary`]; resolved to the default here.
    pub reasoning_summary: bool,
    /// See [`ProfileConfig::cyber_access_program`]; trimmed, and `None` when blank.
    pub cyber_access_program: Option<String>,
    /// See [`ProfileConfig::parameters`]; as the body carries them, empty on a backend that reads
    /// none.
    pub parameters: serde_json::Map<String, serde_json::Value>,
    /// See [`AccountConfig::prompt_cache_key`]; resolved to the default here.
    pub prompt_cache_key: bool,
    /// See [`AccountConfig::stream_usage`]; resolved to the default here.
    pub stream_usage: bool,
    /// See [`AccountConfig::max_tool_name_bytes`]; resolved to the backend's here.
    pub max_tool_name_bytes: usize,
}
/// The selected profile's name, read straight off disk without resolving anything else.
///
/// Exists for the one caller that opens the store *before* config is resolved: the `meka account`
/// and `meka profile` subcommands deliberately skip [`ResolvedConfig::resolve`], and opening the
/// store is what carries an older one forward. Without this, which command a user happened to run
/// first would decide what their existing sessions record as their profile.
///
/// *Selection* errors are dropped rather than reported: the caller is on its way to a command that
/// works fine with no profile configured, and the migration context this feeds does not need the
/// reason: it takes an absent name as "nothing resolved" and leaves those rows alone. A config
/// that could not be **read** is a different answer and is raised, via
/// [`load_config_file_or_err`], for the reason that function already gives: "empty" and "your
/// profiles are gone" are indistinguishable to a caller with no `validate()` behind it.
///
/// The ledger is the sharpest instance of that. It stamps whatever this returns onto every session
/// with no recorded profile, once and irreversibly, so swallowing a parse error here would turn
/// one typo in `config.toml` into every session permanently recorded against no profile, with
/// `default_profile` naming a perfectly good one three lines above the typo. Nothing would say
/// so: the store is stamped at head, the step never runs again, and the command exits 0.
pub fn default_profile_on_disk(
    directories: &Directories,
    requested: Option<&str>,
) -> crate::error::Result<Option<String>> {
    let config_file = load_config_file_or_err(directories)?;
    let (source, requested) = match requested {
        Some(name) => (ProfileRequest::Flag, Some(name.to_string())),
        None => (
            ProfileRequest::DefaultProfile,
            config_file.default_profile.clone(),
        ),
    };
    let (active, _error) = select_profile(requested, source, &config_file.profiles);
    Ok(active)
}
/// The account a profile names, or why it cannot be found.
///
/// The one place a profile's `account` is followed, so every reader refuses a dangling one in the
/// same words. Refuses rather than falling back: a profile whose account is gone cannot bill
/// anything, and quietly running it on another account is the failure the split exists to prevent.
pub fn account_for<'a>(
    profile_name: &str,
    profile: &ProfileConfig,
    accounts: &'a std::collections::BTreeMap<String, AccountConfig>,
) -> std::result::Result<&'a AccountConfig, String> {
    accounts.get(&profile.account).ok_or_else(|| {
        let refusal = crate::text::unknown_name("account", &profile.account, accounts.keys());
        if accounts.is_empty() {
            format!(
                "profile '{profile_name}': {refusal}; create it with `meka account add {}`",
                profile.account
            )
        } else {
            format!("profile '{profile_name}': {refusal}")
        }
    })
}
/// Resolve one named profile through its account, applying the process-level fallbacks for the
/// two settings that have them. Nothing overrides a field inside a profile or an account, so there
/// is nothing else to apply.
///
/// `session_context_window` is `[session].context_window` and `default_thinking_budget` is
/// `[thinking].budget`; a profile's own value takes precedence over either. The two are spelled
/// differently on the way out because they are consumed differently: the call sites in `main.rs`
/// apply [`DEFAULT_CONTEXT_WINDOW`] when the window is still unset, while the
/// budget is defaulted here because every consumer needs a number.
pub fn resolve_profile(
    profile: &ProfileConfig,
    account: &AccountConfig,
    session_context_window: Option<u64>,
    default_thinking_budget: Option<u64>,
    // Received rather than resolved here, because resolving it is not a pure function: for a
    // `claude-subscription` account that states none, [`resolve_device_id`] mints one and rewrites
    // the user's `config.toml` under the config lock. This runs per request (every
    // `resolved_profile`, every `profile_context_window`, every `/status`) against the snapshot of
    // accounts the registry holds, so a resolver called from in here would never see the value it
    // had just persisted and would mint and write a new identifier every time.
    device_id: String,
) -> std::result::Result<ProfileSettings, String> {
    // The one place an account's `backend` is read as a `Backend`, so every later reader holds the
    // enum.
    let backend = account
        .backend
        .parse::<Backend>()
        .map_err(|error| format!("account '{}': {error}", profile.account))?;
    Ok(ProfileSettings {
        account: profile.account.clone(),
        backend,
        base_url: account.base_url.clone(),
        oauth_token_url: account.oauth_token_url.clone(),
        client_id: account.client_id.clone(),
        interleaved_thinking: account.interleaved_thinking.unwrap_or(true),
        device_id,
        model: profile.model.clone(),
        fallbacks: profile.fallbacks.clone(),
        context_window: profile.context_window.or(session_context_window),
        max_output_tokens: profile.max_output_tokens,
        max_request_bytes: profile
            .max_request_bytes
            .and_then(|bytes| usize::try_from(bytes).ok()),
        // Pure passthrough for every backend: whatever the profile sets goes to the provider
        // verbatim (the provider trims and lowercases it). Unset means the field is omitted and
        // the provider applies its own default. An invalid value is the user's to own.
        effort: profile.effort.clone(),
        vision: profile.vision.unwrap_or(true),
        deferred_tools: crate::config::DeferredTools::resolve(
            profile.deferred_tools,
            backend,
            account.base_url.is_some(),
        )?,
        thinking: profile.thinking.unwrap_or_default(),
        thinking_budget: profile
            .thinking_budget
            .or(default_thinking_budget)
            .unwrap_or(DEFAULT_THINKING_BUDGET_TOKENS),
        cache_control: profile.cache_control.unwrap_or(true),
        thinking_display: profile.thinking_display.unwrap_or_default(),
        encrypted_reasoning: profile.encrypted_reasoning.unwrap_or(true),
        reasoning_summary: profile.reasoning_summary.unwrap_or(true),
        cyber_access_program: stated_text(profile.cyber_access_program.as_deref())
            .map(|program| program.trim().to_string()),
        parameters: request_parameters(backend, profile.parameters.as_ref())?,
        prompt_cache_key: account.prompt_cache_key.unwrap_or(true),
        stream_usage: account.stream_usage.unwrap_or(true),
        // Only where the backend reads it: a hand-edited file can state it anywhere, and load warns
        // that it is never read, which has to be so.
        max_tool_name_bytes: account
            .max_tool_name_bytes
            .filter(|_| backend.reads_account_key("max_tool_name_bytes"))
            .unwrap_or(backend.max_tool_name_bytes()),
    })
}
/// A profile's `parameters` as the request body carries them, each a top-level field sent as
/// written, or why the profile cannot run with them.
///
/// The one check, through [`resolve_profile`], which load, a session's resolution and every write
/// door's reparse all reach. A field `backend` writes itself is refused naming the setting that
/// decides it, since either owner winning would make the other's setting a lie, and so is a key it
/// writes inside a field that is otherwise the provider's. A value is held to what JSON can carry
/// on every backend, so whatever a profile states can be shown; the map is empty on a backend that
/// reads no `parameters`, where load warns and the write doors refuse.
pub fn request_parameters(
    backend: Backend,
    parameters: Option<&toml::Table>,
) -> std::result::Result<serde_json::Map<String, serde_json::Value>, String> {
    let Some(parameters) = parameters else {
        return Ok(serde_json::Map::new());
    };
    let sent = backend.reads_profile_key("parameters");
    parameters
        .iter()
        .filter_map(|(field, value)| {
            let checked = check_parameter(backend, field, value);
            (sent || checked.is_err()).then_some(checked)
        })
        .collect()
}
/// One field of `parameters` as the body carries it, or why it cannot be.
fn check_parameter(
    backend: Backend,
    field: &str,
    value: &toml::Value,
) -> std::result::Result<(String, serde_json::Value), String> {
    if field.trim().is_empty() {
        return Err("a field of `parameters` needs a name".to_string());
    }
    let written_by_meka = |path: &str, decided_by: Option<&str>| match decided_by {
        Some(setting) => {
            format!("`parameters.{path}` is written by Meka on '{backend}'; set {setting} instead")
        }
        None => format!("`parameters.{path}` is written by Meka on '{backend}'; remove it"),
    };
    let mut keys_inside = Vec::new();
    for reserved in backend
        .reserved_request_fields()
        .iter()
        .filter(|reserved| reserved.field == field)
    {
        match reserved.key {
            None => return Err(written_by_meka(field, reserved.decided_by)),
            Some(key) => keys_inside.push((key, reserved.decided_by)),
        }
    }
    // Meka writes keys inside this field and the provider owns the rest of it, so the two share it
    // only as a table, key by key.
    if !keys_inside.is_empty() {
        let toml::Value::Table(stated) = value else {
            return Err(format!(
                "`parameters.{field}` holds fields Meka writes on '{backend}'; state it as a table"
            ));
        };
        if let Some((key, decided_by)) = keys_inside
            .into_iter()
            .find(|(key, _)| stated.contains_key(*key))
        {
            return Err(written_by_meka(&format!("{field}.{key}"), decided_by));
        }
    }
    Ok((
        field.to_string(),
        parameter_to_json(&format!("parameters.{field}"), value)?,
    ))
}
/// One `parameters` value as JSON, or why a request cannot carry it.
///
/// Converted by hand rather than by deserializing the table into `serde_json::Value`, which reads
/// a date as an object holding `toml`'s private field and a NaN as `null`, both without a word.
fn parameter_to_json(
    path: &str,
    value: &toml::Value,
) -> std::result::Result<serde_json::Value, String> {
    Ok(match value {
        toml::Value::String(text) => serde_json::Value::String(text.clone()),
        toml::Value::Integer(number) => serde_json::Value::from(*number),
        toml::Value::Float(number) => serde_json::Number::from_f64(*number)
            .map(serde_json::Value::Number)
            .ok_or_else(|| format!("`{path}` is not a finite number"))?,
        toml::Value::Boolean(flag) => serde_json::Value::Bool(*flag),
        toml::Value::Datetime(_) => {
            return Err(format!(
                "`{path}` is a date or time, which a request cannot carry"
            ));
        }
        toml::Value::Array(items) => serde_json::Value::Array(
            items
                .iter()
                .enumerate()
                .map(|(index, item)| parameter_to_json(&format!("{path}[{index}]"), item))
                .collect::<std::result::Result<_, _>>()?,
        ),
        toml::Value::Table(table) => serde_json::Value::Object(
            table
                .iter()
                .map(|(key, item)| {
                    Ok((
                        key.clone(),
                        parameter_to_json(&format!("{path}.{key}"), item)?,
                    ))
                })
                .collect::<std::result::Result<_, String>>()?,
        ),
    })
}
/// The `claude-subscription` device identifier for one account, seeding and persisting one when
/// the account states none.
///
/// Empty for every other backend. Deliberately separate from [`resolve_profile`], which callers
/// reach on every request: this one writes `config.toml`, so it belongs where a caller can arrange
/// to ask exactly once. `meka_provider::ProviderRegistry` memoises it per account.
pub fn resolve_device_id(
    directories: &Directories,
    backend: Backend,
    account_name: &str,
    configured: Option<&str>,
) -> crate::error::Result<String> {
    device_id::resolve(directories, Some(backend), Some(account_name), configured)
}
/// The profile a name denotes, or [`crate::error::MekaError::ProfileNotConfigured`] naming the
/// ones that exist.
///
/// The one predicate for "is this a configured profile", asked by every door that takes a profile
/// name: `--profile` and `default_profile` selection, a resume repin, `/profile` and its HTTP and
/// ACP twins, `meka profile use`, an installation edit of a profile, an import's `--profile` and
/// the profile an archive's session names, and the registry resolving the profile a session's row
/// records. Refuses rather than falling back to
/// the default, because a session names the profile it runs on and quietly running it elsewhere
/// bills another account and loses the reasoning replay.
///
/// Unconditional on the name, the empty one included: a row that names none is the migration
/// module's to explain, and a branch here would be this reader knowing an older Meka wrote the
/// store.
pub fn require_profile<'a>(
    name: &str,
    profiles: &'a std::collections::BTreeMap<String, ProfileConfig>,
) -> crate::error::Result<&'a ProfileConfig> {
    profiles
        .get(name)
        .ok_or_else(|| crate::error::MekaError::ProfileNotConfigured {
            name: name.to_string(),
            known: profiles.keys().cloned().collect(),
        })
}
/// The model a profile names, refused when it names none or an empty one.
///
/// One predicate for every door that needs a model in hand: startup validation of the default
/// profile, the registry resolving the profile a session names, and both `meka profile` write
/// doors. `""` is what makes this more than an `is_none()`: TOML admits it, the option check does
/// not see it, and the empty string would go to the provider as the model's name.
pub fn require_model<'a>(profile: &str, model: Option<&'a str>) -> crate::error::Result<&'a str> {
    match model {
        Some(model) if !model.trim().is_empty() => Ok(model),
        _ => Err(crate::error::MekaError::ProfileNamesNoModel {
            profile: profile.to_string(),
        }),
    }
}
/// `config.toml`'s `[accounts.*]` and `[profiles.*]` as a process knows them, and the default
/// they pick: what a run resolves at startup and every session on a host resolves against.
///
/// A snapshot, replaced whole and only when a host serves the file, after a write of its own or a
/// reload (`meka_runtime::assembly::SharedDeps::write_installation`). Never re-read per request:
/// `config.toml` is hand-edited and has no change feed, so a half-written file could take a
/// running server's sessions down, and which account a turn bills would depend on when the turn
/// happened to run. A `meka profile add` in another process is therefore invisible to a running
/// `meka serve` until the file is next served, and `POST /v1/sessions` answers "not configured"
/// about a profile `meka profile list` shows; documented for users at
/// `docs/book/src/configuration/overview.md` § "When edits take effect".
/// The credential behind an account is *not* snapshotted (see `CachedProvider` in the provider
/// registry), because that one has a writer Meka owns.
#[derive(Debug, Clone)]
pub struct ProfileCatalog {
    pub accounts: std::collections::BTreeMap<String, AccountConfig>,
    pub profiles: std::collections::BTreeMap<String, ProfileConfig>,
    /// The profile a session that names none runs on, or why there is none, as
    /// [`select_default`] decides it, for the host to word.
    pub default_profile: std::result::Result<String, ProfileRefusal>,
    /// `[session].context_window`, which a profile's own value takes precedence over. In the
    /// catalog with the profiles it completes, so serving the file serves it with them, and a
    /// profile is never run on a window the file it was validated against does not state.
    pub session_context_window: Option<u64>,
    /// `[thinking].budget`, the seed a profile stating no `thinking_budget` of its own falls back
    /// to, beside the profiles for the same reason. Held unresolved for the reason
    /// [`Self::session_context_window`] is: resolving it through any one profile would make that
    /// profile's budget everyone else's.
    pub default_thinking_budget: Option<u64>,
}

impl ProfileCatalog {
    /// The catalog of a parsed `config.toml`: `requested` is `--profile`, else the file's
    /// `default_profile` decides.
    pub fn from_file(config_file: &ConfigFile, requested: Option<&str>) -> Self {
        let mut catalog = Self::select(
            config_file.accounts.clone(),
            config_file.profiles.clone(),
            requested,
            config_file.default_profile.as_deref(),
        );
        catalog.session_context_window = config_file
            .session
            .as_ref()
            .and_then(|session| session.context_window);
        catalog.default_thinking_budget = config_file
            .thinking
            .as_ref()
            .and_then(|thinking| thinking.budget);
        catalog
    }

    /// The catalog over `accounts` and `profiles`, the default selected as a run selects it:
    /// `requested` is `--profile`, else `configured_default` is the file's `default_profile`.
    pub fn select(
        accounts: std::collections::BTreeMap<String, AccountConfig>,
        profiles: std::collections::BTreeMap<String, ProfileConfig>,
        requested: Option<&str>,
        configured_default: Option<&str>,
    ) -> Self {
        let (requested, source) = match requested {
            Some(name) => (Some(name.to_string()), ProfileRequest::Flag),
            None => (
                configured_default.map(str::to_string),
                ProfileRequest::DefaultProfile,
            ),
        };
        let default_profile = select_default(requested, source, &profiles);
        Self {
            accounts,
            profiles,
            default_profile,
            session_context_window: None,
            default_thinking_budget: None,
        }
    }
}

/// Whether a session on `profile` may run on `account`: the profile or one it falls back to bills
/// it, or one of them is no longer configured, since a session on a profile since removed still
/// runs on the provider it was built with and cannot be shown not to bill it.
pub fn chain_may_bill(catalog: &ProfileCatalog, profile: &str, account: &str) -> bool {
    let mut seen = std::collections::BTreeSet::new();
    let mut pending = vec![profile.to_string()];
    while let Some(current) = pending.pop() {
        if !seen.insert(current.clone()) {
            continue;
        }
        let Some(config) = catalog.profiles.get(&current) else {
            return true;
        };
        if config.account == account {
            return true;
        }
        pending.extend(config.fallbacks.iter().cloned());
    }
    false
}

/// The profile a session that names none runs on, or why there is none: [`select_profile`]'s
/// pick. Selection alone: whether a profile can run is [`refuse_an_unrunnable_profile`]'s to say,
/// asked of every profile wherever a file is held to what startup refuses. The one definition,
/// behind [`ProfileCatalog`]: a run at startup and a host after a write select the same way.
fn select_default(
    requested: Option<String>,
    source: ProfileRequest,
    profiles: &std::collections::BTreeMap<String, ProfileConfig>,
) -> std::result::Result<String, ProfileRefusal> {
    let (selected, error) = select_profile(requested, source, profiles);
    selected.ok_or_else(|| error.unwrap_or(ProfileRefusal::NoProfiles))
}
pub use crate::error::{ProfileRefusal, ProfileRequest};

/// Resolve which profile is active given an explicit request (from `--profile` or
/// `default_profile`) and the configured profiles. Returns `(default_profile, profile_error)`:
/// exactly one is `Some`. A deferred refusal (rather than a hard failure) keeps
/// [`ResolvedConfig::resolve`] infallible; `validate()` surfaces it later with guidance.
pub fn select_profile(
    requested: Option<String>,
    // Where `requested` came from, because the remedy differs; see [`ProfileRefusal::Unknown`].
    source: ProfileRequest,
    profiles: &std::collections::BTreeMap<String, ProfileConfig>,
) -> (Option<String>, Option<ProfileRefusal>) {
    let configured = || profiles.keys().cloned().collect::<Vec<_>>();
    match requested {
        Some(name) => match require_profile(&name, profiles) {
            Ok(_) => (Some(name), None),
            Err(_) => (
                None,
                Some(ProfileRefusal::Unknown {
                    requested: name,
                    source,
                    configured: configured(),
                }),
            ),
        },
        None => match profiles.len() {
            0 => (None, Some(ProfileRefusal::NoProfiles)),
            1 => (profiles.keys().next().cloned(), None),
            _ => (
                None,
                Some(ProfileRefusal::NoDefault {
                    configured: configured(),
                }),
            ),
        },
    }
}
/// Refuse profile `name` when it cannot run: its account is not configured or names a backend
/// Meka does not have, it names no model, or its output cap does not exceed the thinking budget
/// it reasons under. The one check every door that writes a profile, a run's startup and a host
/// serving the file ask of each profile, so no surface serves one a turn would then refuse.
pub fn refuse_an_unrunnable_profile(
    name: &str,
    profile: &ProfileConfig,
    accounts: &std::collections::BTreeMap<String, AccountConfig>,
    default_thinking_budget: Option<u64>,
) -> crate::error::Result<()> {
    let account = account_for(name, profile, accounts).map_err(crate::error::MekaError::Config)?;
    let settings = resolve_profile(
        profile,
        account,
        None,
        default_thinking_budget,
        String::new(),
    )
    .map_err(|error| crate::error::MekaError::Config(format!("profile '{name}': {error}")))?;
    require_model(name, settings.model.as_deref())?;
    validate_max_output_tokens(
        name,
        Some(settings.backend),
        settings.max_output_tokens,
        settings.thinking,
        settings.thinking_budget,
    )
}

/// Refuse the first profile in `profiles` that cannot run, by
/// [`refuse_an_unrunnable_profile`].
pub(crate) fn refuse_unrunnable_profiles(
    accounts: &std::collections::BTreeMap<String, AccountConfig>,
    profiles: &std::collections::BTreeMap<String, ProfileConfig>,
    default_thinking_budget: Option<u64>,
) -> crate::error::Result<()> {
    for (name, profile) in profiles {
        refuse_an_unrunnable_profile(name, profile, accounts, default_thinking_budget)?;
    }
    Ok(())
}

/// Refuse a `max_output_tokens` override that can't produce a valid Claude request: under
/// [`crate::config::ThinkingMode::Budgeted`] the budget is drawn from `max_tokens`, so the cap
/// must exceed it. Surfaced as a config error with clear guidance rather than a provider 400
/// mid-turn. The other two modes send no `budget_tokens` and have no such constraint, and neither
/// do the OpenAI backends.
///
/// Asked once per *profile*, never once per process: the values it reads are stated per profile, so
/// a run that resumes a session onto one profile must not be refused over another's settings, and
/// that session's own pairing must still be checked. [`refuse_an_unrunnable_profile`] asks it of
/// every configured profile; `meka_provider::ProviderRegistry::resolve` asks it of whichever
/// profile a session actually names. Both arguments come from the same
/// [`ProfileSettings`], so a profile is never refused over a number stated nowhere in it.
pub fn validate_max_output_tokens(
    profile: &str,
    backend: Option<Backend>,
    max_output_tokens: Option<u64>,
    thinking: crate::config::ThinkingMode,
    thinking_budget: u64,
) -> crate::error::Result<()> {
    let Some(max_output) = max_output_tokens else {
        return Ok(());
    };
    // The same predicate `/status` and `meka profile add` use: the invariant belongs to the
    // Messages protocol, so every backend that speaks it is in scope and a future one is in scope
    // automatically. Missing a backend here is invisible until a real request is rejected mid-turn,
    // which is what this check exists to pre-empt.
    let speaks_messages = backend.is_some_and(Backend::takes_thinking);
    let budgeted = matches!(thinking, crate::config::ThinkingMode::Budgeted);
    if speaks_messages && budgeted && max_output <= thinking_budget {
        // The remedy names this profile's own keys, never the `[thinking].budget` the budget may
        // have been inherited from. Both fix the refusal; only one of them leaves every other
        // profile budgeting against what it did before.
        return Err(crate::error::MekaError::Config(format!(
            "profile '{profile}': `max_output_tokens` ({max_output}) must exceed `thinking_budget` \
             ({thinking_budget}); raise it in `[profiles.{profile}]`",
        )));
    }
    Ok(())
}
/// Stable per-device identity for `claude-subscription` (embedded in `metadata.user_id`). Other
/// backends get an empty string, so no stub config file is written for an unused value.
pub(crate) mod device_id {
    use std::path::Path;

    use super::{Directories, write_file_atomic};

    /// Lookup order: configured → Claude Code's `~/.claude.json` userID → freshly generated. The
    /// claude.json fallback lets Meka and Claude Code on the same machine share a device identity.
    /// A freshly seeded value is persisted into the account's `[accounts.<name>].device_id` so it
    /// stays stable across runs.
    pub(crate) fn resolve(
        directories: &Directories,
        backend: Option<super::Backend>,
        account_name: Option<&str>,
        configured: Option<&str>,
    ) -> crate::error::Result<String> {
        if backend != Some(super::Backend::ClaudeSubscription) {
            return Ok(String::new());
        }

        // The account's `device_id`, already deserialized, wins.
        if let Some(id) = configured
            && !id.is_empty()
        {
            return Ok(id.to_string());
        }

        let (id, source) = match read_claude_code_user_id(dirs::home_dir()) {
            Some(id) => (id, "~/.claude.json"),
            None => (generate()?, "random"),
        };
        tracing::info!("seeded claude-subscription device_id from {source}");

        // With no config path or account name the id is still used for this run, just not saved.
        if let (Some(account), Some(path)) = (account_name, directories.config_file())
            && let Err(error) = persist(directories, &path, account, &id)
        {
            tracing::warn!("failed to persist device_id: {error}");
        }
        Ok(id)
    }

    /// A fresh device id: 32 random bytes as lowercase hex.
    pub(super) fn generate() -> crate::error::Result<String> {
        let mut bytes = [0u8; 32];
        getrandom::fill(&mut bytes).map_err(std::io::Error::from)?;
        Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
    }

    /// Claude Code's `userID`, read from the `.claude.json` under `home`.
    pub(super) fn read_claude_code_user_id(home: Option<std::path::PathBuf>) -> Option<String> {
        read_user_id_from(&home?.join(".claude.json"))
    }

    pub(crate) fn read_user_id_from(path: &Path) -> Option<String> {
        let contents = match std::fs::read_to_string(path) {
            Ok(contents) => contents,
            // Absent is the ordinary state of a machine without Claude Code, and nothing about it
            // is actionable; a file that is there but cannot be read is.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                tracing::debug!(
                    "no user-id file at '{path}': {error}",
                    path = path.display()
                );
                return None;
            }
            Err(error) => {
                tracing::warn!(
                    "failed to read user-id file '{path}': {error}",
                    path = path.display()
                );
                return None;
            }
        };
        let document: serde_json::Value = match serde_json::from_str(&contents) {
            Ok(document) => document,
            Err(error) => {
                tracing::warn!(
                    "failed to parse user-id file '{path}': {error}",
                    path = path.display()
                );
                return None;
            }
        };
        let id = document.get("userID")?.as_str()?.trim();
        if id.is_empty() {
            return None;
        }
        Some(id.to_string())
    }

    pub(crate) fn persist(
        directories: &Directories,
        path: &Path,
        account: &str,
        id: &str,
    ) -> std::io::Result<()> {
        // Under the config lock because this runs the first time `ProviderRegistry::device_id_for`
        // resolves a `claude-subscription` account that states no device id, so a plain `meka`
        // launch competes with whatever `meka mcp add` is doing in the next terminal.
        let _lock = super::lock_config_file(directories)?;
        let contents = std::fs::read_to_string(path).unwrap_or_default();
        let mut document: toml_edit::DocumentMut = contents
            .parse()
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;

        // The account's table already exists, since the profile was resolved through it; a shape
        // that does not match is left alone rather than rewritten.
        let Some(item) = document
            .get_mut("accounts")
            .and_then(|accounts| accounts.get_mut(account))
        else {
            return Ok(());
        };
        let Some(table) = item.as_table_like_mut() else {
            return Ok(());
        };
        table.insert("device_id", toml_edit::value(id));
        // `insert` appends, so without this the one key Meka writes for itself would trail whatever
        // the table already held. Sorting is cheap and leaves the file in the order the reference
        // documents, which is what every other writer guarantees.
        super::sort_account_keys(item);

        write_file_atomic(path, &document.to_string())
    }
}

#[cfg(test)]
mod tests;
