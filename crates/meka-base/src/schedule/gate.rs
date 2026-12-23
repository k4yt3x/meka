//! A schedule's gate: the probe it runs, the predicate applied to the result, and why a fire was
//! withheld.

use super::*;

/// How a gate obtains the value it judges.
///
/// Split from [`GatePredicate`] because the two answer different questions and only one of them is
/// shell-shaped. Welded together, an exit-code predicate is meaningless for anything but a command,
/// and a tool result containing a timestamp can only ever be described as "changed".
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GateProbe {
    /// A shell command, run unsandboxed. Requires `unrestricted`; see
    /// [`crate::permission::Permission::allows_unattended_shell`].
    Shell { command: String },
    /// A tool call, by the same name the model would use (`mcp__server__tool`, or a built-in).
    ///
    /// Deliberately *not* held to `unrestricted`: a structured call to a server the operator
    /// configured is not a bare `sh -c` with Meka's environment, so the bar is the tool's own
    /// level. See [`gate_probe_is_authorized`].
    Tool {
        name: String,
        arguments: serde_json::Value,
    },
}
impl GateProbe {
    /// Discriminant stored in `schedules.gate_kind`, mirroring [`Timing::kind_str`] so a row
    /// can be read for its shape without parsing the spec.
    pub fn kind_str(&self) -> &'static str {
        match self {
            Self::Shell { .. } => "shell",
            Self::Tool { .. } => "tool",
        }
    }

    /// How the probe reads in a listing, short enough for a one-line summary.
    ///
    /// A tool's arguments are deliberately absent. They can be long and can carry a token the
    /// caller pasted into a gate, and this feeds a `Check` column and an HTTP field. Where the
    /// arguments matter, use [`Self::detail`].
    pub fn summary(&self) -> String {
        match self {
            Self::Shell { command } => command.clone(),
            Self::Tool { name, .. } => name.clone(),
        }
    }

    /// The probe with its kind named and a tool's arguments attached, for the one reader that needs
    /// them.
    ///
    /// `schedule_list` is that reader: the model wrote those arguments and cannot otherwise read
    /// back what it created, so a gate it built with the wrong `since` looks identical to a correct
    /// one. Every other surface stays on [`Self::summary`], because the operator's listing and the
    /// HTTP view are read by parties who did not author the schedule.
    ///
    /// The kind is named because the two are otherwise indistinguishable where a tool's name would
    /// also be a valid command: `web_fetch` as a shell gate and `web_fetch` as a tool gate would
    /// render identically, and they are an unsandboxed `sh -c` and a structured call. The model
    /// needs the difference to recreate the schedule it is reading back.
    pub fn detail(&self) -> String {
        match self {
            Self::Shell { command } => format!("shell {command}"),
            Self::Tool { name, arguments } => match arguments {
                // An omitted or empty argument object is the common case and adds nothing.
                serde_json::Value::Null => format!("tool {name}"),
                serde_json::Value::Object(fields) if fields.is_empty() => format!("tool {name}"),
                other => format!("tool {} {}", name, truncate_gate_output(&other.to_string())),
            },
        }
    }
}
/// Which value a [`GatePredicate::At`] test is applied to, and how.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(try_from = "String", into = "String")]
pub enum PointerTest {
    /// A non-empty array, object or string, or any non-null scalar.
    NotEmpty,
    /// The inverse, including a pointer that resolves to nothing.
    Empty,
    /// The pointed-at value differs from the previous evaluation's.
    Changed,
}

impl PointerTest {
    /// Every test, in the order a refusal lists them.
    pub(crate) const ALL: [PointerTest; 3] = [Self::NotEmpty, Self::Empty, Self::Changed];

    /// The test's one spelling: `when.is`, the stored gate and the listing.
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::NotEmpty => "not_empty",
            Self::Empty => "empty",
            Self::Changed => "changed",
        }
    }
}

impl std::fmt::Display for PointerTest {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.name())
    }
}

impl std::str::FromStr for PointerTest {
    type Err = String;

    /// Refuses with the names that would have been accepted.
    fn from_str(value: &str) -> std::result::Result<Self, Self::Err> {
        Self::ALL
            .iter()
            .copied()
            .find(|test| test.name() == value)
            .ok_or_else(|| {
                format!(
                    "'{value}' is not a pointer test. Supported: {}",
                    Self::ALL.map(Self::name).join(", ")
                )
            })
    }
}

impl TryFrom<String> for PointerTest {
    type Error = String;

    fn try_from(value: String) -> std::result::Result<Self, Self::Error> {
        value.parse()
    }
}

impl From<PointerTest> for String {
    fn from(test: PointerTest) -> Self {
        test.name().to_string()
    }
}
/// What the probe's result has to look like for the schedule to fire.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GatePredicate {
    /// The whole output differs from the previous evaluation's. Edge-triggered: "tell me when the
    /// build *finishes*", not "tell me every 30s while it is running".
    Changed,
    /// The probe reported success: a shell command exiting 0, or a tool call that did not come back
    /// as an error. Level-triggered, for "is this true yet".
    Succeeded,
    /// The output matches a regular expression.
    Matches { pattern: String },
    /// A JSON pointer into the result satisfies `is`.
    ///
    /// The reason this exists. A structured result carrying anything self-moving (a `checked_at`, a
    /// request id) is different on every single call, so [`Self::Changed`] over the whole of it
    /// fires every interval and costs exactly the turns a gate is supposed to save. Pointing at the
    /// part that matters is the only honest way to watch one.
    At { pointer: String, is: PointerTest },
}
impl GateProbe {
    /// Parse the `check` half of a gate request.
    ///
    /// Hand-written rather than derived because the request shape and the stored shape answer to
    /// different readers. Storage is Meka talking to itself and uses serde's tagging; a request is
    /// authored by a model or typed into a `curl`, so it reads `{"command": ...}` rather than
    /// `{"shell": {"command": ...}}`, and a wrong one has to say what was wrong.
    pub fn parse_request(value: Option<&serde_json::Value>) -> std::result::Result<Self, String> {
        let Some(object) = value.and_then(|value| value.as_object()) else {
            return Err("`check` must be an object naming either `command` or `tool`".to_string());
        };
        let command = request_string(object, "check.command", "command")?;
        let tool = request_string(object, "check.tool", "tool")?;
        match (command, tool) {
            (Some(command), None) => Ok(Self::Shell {
                command: command.to_string(),
            }),
            (None, Some(name)) => {
                // Checked against the shape the tool schema declares. Anything else reaches the
                // tool as null arguments, so the gate errors on every interval instead of being
                // refused once, here, by the door that could have said which field was wrong.
                let arguments = match object.get("arguments") {
                    None | Some(serde_json::Value::Null) => serde_json::json!({}),
                    Some(value) if value.is_object() => value.clone(),
                    Some(_) => {
                        return Err("`check.arguments` must be an object".to_string());
                    }
                };
                Ok(Self::Tool {
                    name: name.to_string(),
                    arguments,
                })
            }
            // Naming both is refused rather than resolved by precedence: the two run entirely
            // different things, and guessing which was meant is how a gate ends up watching
            // something nobody asked it to watch.
            (Some(_), Some(_)) => {
                Err("`check` names both `command` and `tool`; use one".to_string())
            }
            (None, None) => Err("`check` must name either `command` or `tool`".to_string()),
        }
    }
}
/// A string field of a gate request, read by the rule every tool argument is (see
/// `crates/meka-tools/src/util.rs`): absent, `null` and blank are not given, and a value of another
/// type is refused by the name `label` gives it. Here rather than through those readers because a
/// gate request is parsed below the tools, for the HTTP route as well as for `schedule_create`.
fn request_string<'a>(
    object: &'a serde_json::Map<String, serde_json::Value>,
    label: &str,
    field: &str,
) -> std::result::Result<Option<&'a str>, String> {
    match object.get(field) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::String(text)) if crate::text::is_blank(text) => Ok(None),
        Some(serde_json::Value::String(text)) => Ok(Some(text)),
        Some(_) => Err(format!("`{label}` must be a string")),
    }
}

impl GatePredicate {
    /// Parse the `when` half of a gate request. Absent means [`Self::Changed`], which is the
    /// predicate most watchers want.
    pub fn parse_request(value: Option<&serde_json::Value>) -> std::result::Result<Self, String> {
        let tests = PointerTest::ALL
            .map(|test| format!("\"{}\"", test.name()))
            .join("|");
        let expected = format!(
            "expected \"changed\", \"succeeded\", {{\"matches\": \"<regex>\"}} or {{\"at\": \
             \"<json pointer>\", \"is\": {tests}}}"
        );

        let Some(value) = value
            .filter(|value| !value.is_null() && !value.as_str().is_some_and(crate::text::is_blank))
        else {
            return Ok(Self::Changed);
        };
        if let Some(word) = value.as_str() {
            return match word.trim() {
                "changed" => Ok(Self::Changed),
                "succeeded" => Ok(Self::Succeeded),
                other => Err(format!(
                    "{}; {expected}",
                    crate::text::unknown_name("gate condition", other, ["changed", "succeeded"])
                )),
            };
        }
        let Some(object) = value.as_object() else {
            return Err(format!("`when` is not a condition; {expected}"));
        };
        // Refused rather than resolved, exactly as `check` refuses naming both `command` and
        // `tool`. Taking `matches` and ignoring `at` would give the model a gate watching something
        // it did not ask for, silently, at both creation doors, and the two halves of a `when` that
        // names both are usually meant as *different* conditions, so neither reading is safe.
        let matches = request_string(object, "when.matches", "matches")?;
        // Blank is a value here, the pointer to the whole document, so only absent and `null` are
        // left out.
        let at = object.get("at").filter(|value| !value.is_null());
        if matches.is_some() && at.is_some() {
            return Err(format!(
                "`when` names both `matches` and `at`; give exactly one. {expected}"
            ));
        }
        if let Some(pattern) = matches {
            // Compiled here so a bad pattern is refused by the door that accepted it, rather than
            // becoming a gate that silently never fires.
            regex::Regex::new(pattern)
                .map_err(|error| format!("`when.matches` does not compile: {error}"))?;
            return Ok(Self::Matches {
                pattern: pattern.to_string(),
            });
        }
        if let Some(pointer) = at {
            let pointer = pointer
                .as_str()
                .ok_or_else(|| "`when.at` must be a JSON pointer such as \"/chats\"".to_string())?;
            if !pointer.is_empty() && !pointer.starts_with('/') {
                return Err(format!(
                    "`when.at` must be a JSON pointer starting with '/', got '{pointer}'"
                ));
            }
            let is = match request_string(object, "when.is", "is")?.map(str::trim) {
                None => PointerTest::NotEmpty,
                Some(word) => word
                    .parse()
                    .map_err(|error| format!("`when.is`: {error}"))?,
            };
            return Ok(Self::At {
                pointer: pointer.to_string(),
                is,
            });
        }
        Err(format!("`when` is not a condition; {expected}"))
    }

    /// How the predicate reads in a listing.
    pub fn summary(&self) -> String {
        match self {
            Self::Changed => "changed".to_string(),
            Self::Succeeded => "succeeded".to_string(),
            Self::Matches { pattern } => format!("matches /{pattern}/"),
            Self::At { pointer, is } => format!("{pointer} {is}"),
        }
    }
}
/// The cheap check that decides whether a due schedule spends a model turn.
///
/// This is the whole reason a 30-second cadence is affordable: without it, watching something costs
/// one model turn per interval whether or not anything happened.
#[derive(Debug, Clone)]
pub struct Gate {
    pub probe: GateProbe,
    pub predicate: GatePredicate,
    /// The comparison baseline from the last evaluation, for the predicates that need one. `None`
    /// until the first run, at which point the schedule fires: with nothing to compare against,
    /// "changed" is the honest answer, and it also proves the gate works rather than leaving
    /// it silently untested.
    ///
    /// Not always the same bytes the turn saw. [`GatePredicate::At`] with [`PointerTest::Changed`]
    /// stores the *pointed-at* value, because storing the whole result would re-admit the moving
    /// field the pointer was chosen to exclude.
    pub last_output: Option<String>,
    /// The permission level the creating session held when this gate was authorized.
    ///
    /// Creation checks the level, but creation is a moment and the row outlives it: the session
    /// drops to `read`, or `meka serve --permission read` restarts and inherits the schedule, and
    /// without this field nothing downstream can tell that the authority behind the gate is
    /// gone. Carrying the level on the row is what lets `meka_runtime::scheduler::prepare`
    /// re-check it at fire time instead of trusting a decision made days ago.
    pub permission: crate::permission::Permission,
}
/// The parts of a gate that round-trip through `schedules.gate_spec_json` as one JSON value.
///
/// `last_output` and `permission` stay in their own columns: the first is rewritten on every
/// evaluation and the second is read by the fire-time authority check, and neither wants a
/// parse-and-reserialize to touch it.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct GateSpec {
    #[serde(flatten)]
    pub(crate) probe: GateProbe,
    pub(crate) when: GatePredicate,
}
impl Gate {
    /// The `gate_spec_json` column: probe and predicate as one JSON value.
    pub fn spec(&self) -> String {
        // Both halves are Meka's own types, so the only way this fails is a serde bug. An empty
        // spec would decode as a corrupt row and refuse the gate, which is the safe direction.
        serde_json::to_string(&GateSpec {
            probe: self.probe.clone(),
            when: self.predicate.clone(),
        })
        .unwrap_or_default()
    }

    /// Rebuild a gate from its columns.
    ///
    /// `kind` is validated against the spec rather than trusted: the two are written together, so
    /// disagreement means a hand-edited or damaged row, and a gate whose stored shape cannot be
    /// read must not resolve to some other shape that happens to parse.
    pub fn from_stored(
        kind: &str,
        spec: &str,
        last_output: Option<String>,
        permission: crate::permission::Permission,
    ) -> std::result::Result<Self, String> {
        let parsed: GateSpec =
            serde_json::from_str(spec).map_err(|error| format!("unreadable gate spec: {error}"))?;
        if parsed.probe.kind_str() != kind {
            return Err(format!(
                "gate_kind '{}' does not match its spec, which describes a '{}' gate",
                kind,
                parsed.probe.kind_str()
            ));
        }
        Ok(Self {
            probe: parsed.probe,
            predicate: parsed.when,
            last_output,
            permission,
        })
    }
}
/// Ceiling on gate stdout carried into a turn. A gate is meant to yield a status line, not a
/// payload; anything past this is truncated so a runaway command cannot push the prompt over the
/// context window.
pub const GATE_OUTPUT_BYTES: usize = 8 * crate::text::KIB;
/// Ceiling on a probe result Meka will parse as JSON, which is a different question from how much
/// of it the turn is shown.
///
/// Separate from [`GATE_OUTPUT_BYTES`] because the two bound different costs. That one bounds the
/// prompt; this one bounds the work an evaluation does, which is the larger number: a `serde_json`
/// `Value` runs several times the size of its input, and a pointer predicate re-serializes the
/// part it judges. A megabyte is far past any status a gate should be reading and far short of
/// what a runaway command can emit.
pub const GATE_PARSE_BYTES: usize = crate::text::MIB;
/// What a gate evaluation decided.
#[derive(Debug, Clone)]
pub struct GateOutcome {
    /// Whether to spend a model turn.
    pub fired: bool,
    /// The probe's result, trimmed and truncated. Handed to the turn as context when `fired`.
    pub output: String,
    /// What to persist as the next evaluation's comparison baseline.
    ///
    /// Usually the same as `output`, and separate from it for one predicate: [`GatePredicate::At`]
    /// with [`PointerTest::Changed`] compares the pointed-at value, so storing the whole result
    /// would re-admit the moving field the pointer exists to exclude and the gate would fire every
    /// interval.
    pub baseline: String,
}
/// What a probe produced, before any predicate is applied to it.
#[derive(Debug, Clone)]
pub struct ProbeOutcome {
    /// The result as text, trimmed and capped at [`GATE_OUTPUT_BYTES`]. What the turn is shown.
    pub text: String,
    /// The machine-readable result, when there is one: a tool's `structuredContent`, or whatever
    /// the untruncated text parsed as.
    pub structured: Option<serde_json::Value>,
    /// Whether the probe itself reported success: exit 0, or a tool call that was not an error.
    pub succeeded: bool,
}
impl ProbeOutcome {
    /// Assemble a result, parsing before truncating.
    ///
    /// The order is the point: `text` is capped at [`GATE_OUTPUT_BYTES`] and gains a truncation
    /// marker, and `meka_runtime::scheduler::pointed_at` falls back to parsing that text whenever
    /// there is no structured value, which is the path every shell probe and most MCP servers take,
    /// so a document over the cap would never parse again. Parsing `raw` keeps the cap bounding
    /// what a runaway probe can push into the turn's context without deciding what the gate may
    /// judge.
    pub fn new(raw: &str, structured: Option<serde_json::Value>, succeeded: bool) -> Self {
        // Applied to a value the caller already parsed, not only to the fallback below: an MCP
        // server's `structuredContent` arrives as a `Value`. Serializing to measure happens once,
        // here, against a predicate that would otherwise re-serialize the same value on every
        // evaluation; the MCP layer parsed it before Meka saw it, so the bound is on what Meka
        // keeps and keeps re-doing.
        let structured = structured.filter(|value| {
            serde_json::to_string(value).is_ok_and(|rendered| rendered.len() <= GATE_PARSE_BYTES)
        });
        let structured = structured.or_else(|| {
            // Bounded separately from the display cap: parsing `raw` is what makes a large result
            // readable, and it would hand a probe that returns hundreds of megabytes a `Value`
            // several times that size, re-serialized whole on the scheduler's own task on every
            // evaluation. Past the limit there is no structured value, so a pointer predicate
            // declines with the same answer it gives for a result it cannot read.
            (raw.len() <= GATE_PARSE_BYTES)
                .then(|| serde_json::from_str::<serde_json::Value>(raw.trim()).ok())
                .flatten()
        });
        Self {
            text: truncate_gate_output(raw),
            structured,
            succeeded,
        }
    }
}
/// Why a gate may not run at a given level.
///
/// One type so the doors that ask (`schedule_create`, `POST /v1/schedules`, and the
/// fire-time re-check in `meka_runtime::scheduler::prepare`) give the same answer for the same
/// state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GateRefusal {
    /// A shell gate is a bare `sh -c` on a timer with nobody watching.
    ShellNeedsUnrestricted,
    /// The tool is not registered, or its server is not connected, right now.
    ToolUnavailable,
    /// The tool resolves above `read`. A gate asks a question; a tool that can act is not one.
    ToolNotReadOnly(crate::permission::Permission),
    /// The tool is read-only, but the session is not even at `read`.
    SessionBelowTool,
    /// The tool is one that stands for a call of another. A gate's probe is the call itself,
    /// dispatched by its name, so it names the tool it means.
    ToolStandsForAnother,
}
impl GateRefusal {
    /// The user- and model-facing reason, naming the level actually held.
    pub fn explain(&self, probe: &GateProbe, level: crate::permission::Permission) -> String {
        match self {
            Self::ShellNeedsUnrestricted => format!(
                "a gate command runs unattended with no sandbox, so it needs `unrestricted` \
                 (currently `{level}`)"
            ),
            // Deliberately not "right now": that reads as transient, and the common cause (a name
            // that does not exist, or a session-scoped tool a gate could never reach) is permanent.
            // The genuinely transient case is a server still connecting, which the reporting
            // surfaces decline to mention until it settles.
            Self::ToolUnavailable => format!(
                "no gate tool named '{}': a gate may call only a read-only tool that does not \
                 depend on the session, and its server must be connected",
                probe.summary()
            ),
            Self::ToolNotReadOnly(required) => format!(
                "gate tool '{}' requires `{}`; a gate may only call a tool that needs `read` or less",
                probe.summary(),
                required
            ),
            Self::SessionBelowTool => format!(
                "gate tool '{}' needs `read` (currently `{}`)",
                probe.summary(),
                level
            ),
            Self::ToolStandsForAnother => format!(
                "gate tool '{}' stands for a call of another tool; a gate names that tool \
                 itself, with its arguments",
                probe.summary()
            ),
        }
    }
}
/// Whether `level` may author or fire this probe, re-resolving the tool every time it is asked.
///
/// Both halves are checked, and both are checked *now* rather than trusted from creation. A
/// schedule authored at `unrestricted` must stop firing its command once the session drops, or a
/// daemon runs an unsandboxed command after the user lowered the level and is entitled to be
/// surprised. And a tool that resolved to `read` when the schedule was written but resolves higher
/// today must stop being a gate, because the operator retuned `tool_permissions` and meant it.
pub fn gate_probe_is_authorized(
    probe: &GateProbe,
    level: crate::permission::Permission,
    tools: Option<&dyn GateTools>,
) -> std::result::Result<(), GateRefusal> {
    match probe {
        GateProbe::Shell { .. } => {
            if level.allows_unattended_shell() {
                Ok(())
            } else {
                Err(GateRefusal::ShellNeedsUnrestricted)
            }
        }
        GateProbe::Tool { name, .. } => {
            if tools.is_some_and(|tools| tools.stands_for_another(name)) {
                return Err(GateRefusal::ToolStandsForAnother);
            }
            // No dispatcher means this process cannot resolve the name, which is the same answer as
            // a disconnected server: not right now.
            let Some(required) = tools.and_then(|tools| tools.resolve(name)) else {
                return Err(GateRefusal::ToolUnavailable);
            };
            // At most `read`, not exactly `read`: a tool an operator pinned to `none` asks even
            // less of the session, and refusing it would read as a complaint that it was too
            // dangerous.
            if !crate::permission::Permission::Read.allows(required) {
                return Err(GateRefusal::ToolNotReadOnly(required));
            }
            if !level.allows(crate::permission::Permission::Read) {
                return Err(GateRefusal::SessionBelowTool);
            }
            Ok(())
        }
    }
}
/// Why `gate` will not fire right now, and the level that answer was reached at.
///
/// One function for three readers: the fire door in `meka_runtime::scheduler::prepare`, the
/// `[Scheduled]` index the model sees every turn, and `schedule_list`, so a held-back schedule
/// reaches the model, which can cancel a schedule it cannot fire, and not only the operator's log.
///
/// The live level is tried first because it is the one that can be put back. A refusal that only
/// the recorded level produces means a row nothing can currently restore, which is a different
/// thing to say.
pub fn gate_withheld_reason(
    gate: &Gate,
    live: crate::permission::Permission,
    tools: Option<&dyn GateTools>,
) -> Option<(GateRefusal, crate::permission::Permission)> {
    if let Err(refusal) = gate_probe_is_authorized(&gate.probe, live, tools) {
        return Some((refusal, live));
    }
    if let Err(refusal) = gate_probe_is_authorized(&gate.probe, gate.permission, tools) {
        return Some((refusal, gate.permission));
    }
    None
}
/// Where a gate's [`GateProbe::Tool`] call is dispatched.
///
/// A trait rather than a concrete handle so `schedule` does not take a dependency on the tool and
/// MCP stacks, which would be circular. `crates/meka-tools/src/tools.rs` supplies the
/// implementation.
#[async_trait::async_trait]
pub trait GateTools: Send + Sync + std::fmt::Debug {
    /// Look up a tool by the name the model would use, and report the permission it currently
    /// resolves to.
    ///
    /// `None` when the name is unknown *or* its server is not connected. Both are the same answer
    /// for a gate: it cannot be evaluated right now, so it has not passed.
    fn resolve(&self, name: &str) -> Option<crate::permission::Permission>;

    /// Whether this name might still resolve once its server finishes connecting.
    ///
    /// Only the *reporting* surfaces ask. Authority does not: a gate whose server is mid-handshake
    /// genuinely cannot run, and [`Self::resolve`] returning `None` is the right answer there. But
    /// saying "not available right now" in the model's `[Scheduled]` block during startup marks a
    /// healthy schedule as dead and then announces it alive again a turn later, which is worse than
    /// saying nothing for the second it takes.
    ///
    /// Defaulted to `false` so a dispatcher with no notion of connecting (every test stub, and any
    /// future non-MCP one) keeps the plain behavior.
    fn is_still_connecting(&self, _name: &str) -> bool {
        false
    }

    /// Whether `name` is a tool that stands for a call of another, which a gate cannot run: its
    /// probe is dispatched by name, with nothing to run the named call in its place. Defaulted to
    /// `false` for a dispatcher that holds no such tool.
    fn stands_for_another(&self, _name: &str) -> bool {
        false
    }

    /// Call it, in the creating session's directory. Only reached once [`Self::resolve`] has
    /// answered and the authority check has passed.
    ///
    /// `cwd` is here and not on `resolve` because only the call needs it: what a tool *requires* is
    /// a property of the tool, while where it runs is a property of the schedule.
    async fn call(
        &self,
        name: &str,
        arguments: &serde_json::Value,
        timeout: Duration,
        cwd: Option<&std::path::Path>,
        session_id: Option<uuid::Uuid>,
    ) -> Result<ProbeOutcome, String>;
}
/// One line of a probe's result, short enough to sit inside a warning.
pub fn elide_for_message(text: &str) -> String {
    const MESSAGE_LINE_MAX_CHARS: usize = 120;
    let first = text.trim().lines().next().unwrap_or_default();
    crate::text::cut_chars(first, MESSAGE_LINE_MAX_CHARS)
}
/// Trim and cap a probe's result. Trimming matters for correctness, not tidiness: most commands
/// emit a trailing newline, and comparing untrimmed output would be fine, but a command whose
/// trailing whitespace varies run to run would fire a `changed` gate forever.
pub fn truncate_gate_output(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.len() <= GATE_OUTPUT_BYTES {
        return trimmed.to_string();
    }
    // Cut on a character boundary so the result is still valid UTF-8.
    let mut end = GATE_OUTPUT_BYTES;
    while end > 0 && !trimmed.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n[gate output truncated]", &trimmed[..end])
}

#[cfg(test)]
mod tests;
