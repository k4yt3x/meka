//! The checklist the agent keeps for multi-step work: the items, the states an item sits in, the
//! operations the `checklist_*` tools apply, and the shared handle every collaborator reads. The
//! tools are `tools::checklist`; this module is the vocabulary, so the turn loop and the frontends
//! can hold a list without holding a tool.
//!
//! The list is the model's own commitments, and a turn cannot end while one is open. The turn loop
//! enforces that; this module only says what open means, in [`is_open`], so the loop, the display
//! and the session record cannot disagree about it.

use std::sync::Arc;

use serde::{Deserialize, Serialize};

/// The tool that appends items.
pub(crate) const ADD_TOOL_NAME: &str = "checklist_add";
/// The tool that changes one item.
pub(crate) const EDIT_TOOL_NAME: &str = "checklist_edit";
/// The tool that returns the list.
pub(crate) const READ_TOOL_NAME: &str = "checklist_read";

/// A background task's id as the list shows it: the prefix `task_list` shows, whether the model
/// named that or the whole id.
pub(crate) fn short_task_id(task: &str) -> &str {
    task.get(..crate::text::ID_PREFIX).unwrap_or(task)
}

/// A state an item sits in while it is on the list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub(crate) enum ChecklistStatus {
    Pending,
    InProgress,
    /// Waiting on something the model cannot move: a person, an event, a background task.
    Deferred,
}

impl ChecklistStatus {
    /// Every value, in the order a refusal lists them.
    pub(crate) const ALL: [ChecklistStatus; 3] = [Self::Pending, Self::InProgress, Self::Deferred];

    /// The state's one spelling, on every surface.
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::InProgress => "in_progress",
            Self::Deferred => "deferred",
        }
    }
}

impl std::fmt::Display for ChecklistStatus {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.name())
    }
}

impl std::str::FromStr for ChecklistStatus {
    type Err = String;

    /// Refuses with the names that would have been accepted.
    fn from_str(value: &str) -> std::result::Result<Self, Self::Err> {
        Self::ALL
            .iter()
            .copied()
            .find(|status| status.name() == value)
            .ok_or_else(|| {
                format!(
                    "'{value}' is not a checklist state. Supported: {}",
                    Self::ALL.map(Self::name).join(", ")
                )
            })
    }
}

impl TryFrom<String> for ChecklistStatus {
    type Error = String;

    fn try_from(value: String) -> std::result::Result<Self, Self::Error> {
        value.parse()
    }
}

impl From<ChecklistStatus> for String {
    fn from(status: ChecklistStatus) -> Self {
        status.name().to_string()
    }
}

/// The HTTP API's schema for a state: a string, one of the spellings [`ChecklistStatus::name`]
/// gives.
#[cfg(feature = "serve")]
impl utoipa::PartialSchema for ChecklistStatus {
    fn schema() -> utoipa::openapi::RefOr<utoipa::openapi::schema::Schema> {
        utoipa::openapi::schema::ObjectBuilder::new()
            .schema_type(utoipa::openapi::schema::Type::String)
            .description(Some("A state an item sits in while it is on the list."))
            .enum_values(Some(Self::ALL.map(Self::name)))
            .into()
    }
}

#[cfg(feature = "serve")]
impl utoipa::ToSchema for ChecklistStatus {}

/// What a model may set an item to: a state it then sits in, or a disposition that takes it off
/// the list. The aliases are spellings a model emits for the same word, accepted so a near miss
/// does not cost a round; Meka writes one spelling.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub(crate) enum StatusWord {
    Pending,
    InProgress,
    Deferred,
    Completed,
    Canceled,
}

impl StatusWord {
    /// The spellings a model emits for a word beside its own, each read as that word.
    const ALIASES: [(&'static str, StatusWord); 15] = [
        ("wip", Self::InProgress),
        ("in-progress", Self::InProgress),
        ("in progress", Self::InProgress),
        ("started", Self::InProgress),
        ("waiting", Self::Deferred),
        ("blocked", Self::Deferred),
        ("later", Self::Deferred),
        ("paused", Self::Deferred),
        ("done", Self::Completed),
        ("complete", Self::Completed),
        ("finished", Self::Completed),
        ("cancelled", Self::Canceled),
        ("skipped", Self::Canceled),
        ("dropped", Self::Canceled),
        ("wontfix", Self::Canceled),
    ];
    /// Every word, in the order a refusal lists them.
    pub(crate) const ALL: [StatusWord; 5] = [
        Self::Pending,
        Self::InProgress,
        Self::Deferred,
        Self::Completed,
        Self::Canceled,
    ];

    /// The word's one spelling.
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::InProgress => "in_progress",
            Self::Deferred => "deferred",
            Self::Completed => "completed",
            Self::Canceled => "canceled",
        }
    }

    /// The state an item sits in under this word, or `None` for a disposition.
    const fn state(self) -> Option<ChecklistStatus> {
        match self {
            Self::Pending => Some(ChecklistStatus::Pending),
            Self::InProgress => Some(ChecklistStatus::InProgress),
            Self::Deferred => Some(ChecklistStatus::Deferred),
            Self::Completed | Self::Canceled => None,
        }
    }
}

impl std::fmt::Display for StatusWord {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.name())
    }
}

impl std::str::FromStr for StatusWord {
    type Err = String;

    /// The word by its own spelling or an alias; refuses with the spellings Meka writes.
    fn from_str(value: &str) -> std::result::Result<Self, Self::Err> {
        Self::ALL
            .iter()
            .map(|word| (word.name(), *word))
            .chain(Self::ALIASES)
            .find(|(spelling, _)| *spelling == value)
            .map(|(_, word)| word)
            .ok_or_else(|| {
                format!(
                    "'{value}' is not a status. Supported: {}",
                    Self::ALL.map(Self::name).join(", ")
                )
            })
    }
}

impl TryFrom<String> for StatusWord {
    type Error = String;

    fn try_from(value: String) -> std::result::Result<Self, Self::Error> {
        value.parse()
    }
}

impl From<StatusWord> for String {
    fn from(word: StatusWord) -> Self {
        word.name().to_string()
    }
}

/// One item on the list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "serve", derive(utoipa::ToSchema))]
pub(crate) struct ChecklistItem {
    pub(crate) id: u64,
    pub(crate) text: String,
    pub(crate) status: ChecklistStatus,
    /// Why the item waits; present on every deferred item.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) reason: Option<String>,
    /// The background task a deferred item waits on, as the model named it: the full id or the
    /// short prefix `task_list` shows. Kept as named rather than resolved, because the list is
    /// recovered from the model's calls and a resolution the call does not carry could not be.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) task: Option<String>,
}

/// The list: open items only, with the id the next one takes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ChecklistState {
    /// Never reused: an edit names an id, and a reused one would land on a different item than
    /// the model meant.
    next_id: u64,
    pub(crate) items: Vec<ChecklistItem>,
}

impl Default for ChecklistState {
    fn default() -> Self {
        Self {
            next_id: 1,
            items: Vec::new(),
        }
    }
}

/// A background task whose outcome the model has been given, as [`is_open`] and [`format_item`]
/// take it: the id and how it ended, in the words the report led with. A task that has merely
/// exited is not one of these: until its report lands, at a round boundary of a running turn or as
/// a turn of its own, the model has nothing to act on, so an item deferred on it keeps waiting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReportedTask {
    pub(crate) id: String,
    /// "finished", "failed", "was canceled" or "was interrupted": a predicate for a sentence
    /// about the task.
    pub(crate) ended: &'static str,
}

/// The task under `item`, among `reported`, when the item waits on one that has reported.
///
/// Matched by prefix the way `task_cancel` resolves the same argument, folded the same way: the
/// model may have named the short id in either case, and the tool that accepted it checked that
/// it named one task of the session through that resolver, so this has to agree with it or an
/// item accepted as deferred on a task never reopens.
pub(crate) fn reported_task<'a>(
    item: &ChecklistItem,
    reported: &'a [ReportedTask],
) -> Option<&'a ReportedTask> {
    let named = crate::text::id_prefix_for_matching(item.task.as_deref()?);
    reported.iter().find(|task| task.id.starts_with(&named))
}

/// Whether `item` still binds the turn: pending, in progress, or deferred on a task whose outcome
/// has since been reported, so the model has to finish it, cancel it or defer it again.
pub(crate) fn is_open(item: &ChecklistItem, reported: &[ReportedTask]) -> bool {
    match item.status {
        ChecklistStatus::Pending | ChecklistStatus::InProgress => true,
        ChecklistStatus::Deferred => reported_task(item, reported).is_some(),
    }
}

/// An item to add: validated text and the state it starts in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NewItem {
    pub(crate) text: String,
    pub(crate) status: ChecklistStatus,
}

/// One edit, as `checklist_edit` and the replay both read it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ItemEdit {
    pub(crate) id: u64,
    pub(crate) status: Option<StatusWord>,
    pub(crate) reason: Option<String>,
    pub(crate) task: Option<String>,
    pub(crate) text: Option<String>,
}

/// What an edit did to its item.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EditOutcome {
    /// The item stays, in `status`.
    Kept(ChecklistStatus),
    /// The item left the list under this disposition.
    Removed(StatusWord),
}

/// What an item becomes under an edit the rules allow.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Change {
    Keep {
        status: ChecklistStatus,
        reason: Option<String>,
        task: Option<String>,
    },
    Remove(StatusWord),
}

/// An edit checked against the rules and ready to apply. Planning and applying are two steps so
/// a caller with a question the list cannot answer, whether the task the item would wait on is
/// one it may wait on, can ask it between them, ahead of any change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PlannedEdit {
    index: usize,
    change: Change,
    text: Option<String>,
}

impl PlannedEdit {
    /// The background task the item waits on once this is applied, named or kept.
    pub(crate) fn task(&self) -> Option<&str> {
        match &self.change {
            Change::Keep {
                task: Some(task), ..
            } => Some(task),
            _ => None,
        }
    }
}

/// The object form of an item to add. Unknown keys are refused rather than dropped: a `reason`
/// or a `task` here is a deferral the model meant to record, and an add that silently kept the
/// item pending would lose it without a word.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ItemObject {
    text: String,
    #[serde(default, deserialize_with = "deserialize_blank_status")]
    status: Option<StatusWord>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct AddInput {
    /// Each a bare string or an [`ItemObject`], told apart below rather than by an untagged
    /// enum, whose refusal names neither the key nor the value that was wrong.
    #[serde(deserialize_with = "deserialize_items")]
    items: Vec<serde_json::Value>,
    #[serde(default, rename = "scratchpad")]
    _scratchpad: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct EditInput {
    #[serde(deserialize_with = "deserialize_item_id")]
    id: u64,
    #[serde(default, deserialize_with = "deserialize_blank_status")]
    status: Option<StatusWord>,
    #[serde(default, deserialize_with = "crate::text::deserialize_blank_as_none")]
    reason: Option<String>,
    #[serde(default, deserialize_with = "crate::text::deserialize_blank_as_none")]
    task: Option<String>,
    #[serde(default, deserialize_with = "crate::text::deserialize_blank_as_none")]
    text: Option<String>,
    #[serde(default, rename = "scratchpad")]
    _scratchpad: Option<String>,
}

/// An item's `id` by the number rule every tool argument follows, refused naming the field: serde
/// names no field in an error it is handed back.
fn deserialize_item_id<'de, D>(deserializer: D) -> Result<u64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = <serde_json::Value as serde::Deserialize>::deserialize(deserializer)?;
    crate::text::whole_number(&value)
        .and_then(|number| u64::try_from(number).ok())
        .ok_or_else(|| {
            serde::de::Error::custom(format!(
                "'id' must be a non-negative whole number, got {value}"
            ))
        })
}

/// `items` by the list rule every tool argument follows (`tools/util.rs`): one bare string is a
/// list of one, and a blank entry is no entry. Objects pass through to be read below.
fn deserialize_items<'de, D>(deserializer: D) -> Result<Vec<serde_json::Value>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let blank = |item: &serde_json::Value| item.as_str().is_some_and(crate::text::is_blank);
    match serde_json::Value::deserialize(deserializer)? {
        serde_json::Value::Array(items) => {
            Ok(items.into_iter().filter(|item| !blank(item)).collect())
        }
        item @ serde_json::Value::String(_) => {
            Ok(if blank(&item) { Vec::new() } else { vec![item] })
        }
        _ => Err(serde::de::Error::custom(
            "`items` must be a list of texts or objects {text, status}",
        )),
    }
}

/// A `status` by the string rule: blank is not given, as `null` is.
fn deserialize_blank_status<'de, D>(deserializer: D) -> Result<Option<StatusWord>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    crate::text::deserialize_blank_as_none(deserializer)?
        .map(|word| word.trim().parse().map_err(serde::de::Error::custom))
        .transpose()
}

/// The items a `checklist_add` call names, or why it names none. One parser for the tool and
/// the replay, so a call the tool accepted is a call the replay applies.
pub(crate) fn parse_add(input: &serde_json::Value) -> Result<Vec<NewItem>, String> {
    let parsed = AddInput::deserialize(input).map_err(|error| error.to_string())?;
    if parsed.items.is_empty() {
        return Err("`items` must name at least one item".to_string());
    }
    parsed
        .items
        .into_iter()
        .map(|item| {
            let (text, status) = match item {
                serde_json::Value::String(text) => (text, None),
                serde_json::Value::Object(_) => {
                    let ItemObject { text, status } =
                        ItemObject::deserialize(item).map_err(|error| error.to_string())?;
                    (text, status)
                }
                _ => {
                    return Err(
                        "each entry of `items` is a text or an object {text, status}".to_string(),
                    );
                }
            };
            let text = clean_text(&text)?;
            // Only the two states that need nothing else: a deferral carries a reason, and a
            // disposition ends an item, so both go through `checklist_edit`, which asks for what
            // they need.
            let status = match status {
                None | Some(StatusWord::Pending) => ChecklistStatus::Pending,
                Some(StatusWord::InProgress) => ChecklistStatus::InProgress,
                Some(word) => {
                    return Err(format!(
                        "an item is added pending or in_progress; set `{}` with checklist_edit",
                        word.name()
                    ));
                }
            };
            Ok(NewItem { text, status })
        })
        .collect()
}

/// The edit a `checklist_edit` call names, or why it names none. The same one parser.
pub(crate) fn parse_edit(input: &serde_json::Value) -> Result<ItemEdit, String> {
    let parsed = EditInput::deserialize(input).map_err(|error| error.to_string())?;
    Ok(ItemEdit {
        id: parsed.id,
        status: parsed.status,
        reason: parsed.reason,
        task: parsed.task,
        text: parsed.text,
    })
}

/// A text or a reason as the one line it is shown as. The list is read a line per item, by the
/// model and on the screen alike, so a newline in either would fabricate a line that reads as an
/// item of its own; flattened here, at the one door both tools and the replay read through, so
/// the stored words are the shown words.
fn clean_line(text: &str) -> String {
    crate::text::sanitize_to_line(text, usize::MAX)
        .trim()
        .to_string()
}

fn clean_text(text: &str) -> Result<String, String> {
    let text = clean_line(text);
    if text.is_empty() {
        return Err("an item's `text` must not be blank".to_string());
    }
    Ok(text)
}

fn clean_reason(reason: Option<String>, word: StatusWord) -> Result<String, String> {
    reason
        .as_deref()
        .map(clean_line)
        .filter(|reason| !reason.is_empty())
        .ok_or_else(|| format!("`{}` needs a `reason`", word.name()))
}

impl ChecklistState {
    /// Append `items`, returning the ids they took, in order.
    pub(crate) fn add(&mut self, items: Vec<NewItem>) -> Vec<u64> {
        let mut ids = Vec::with_capacity(items.len());
        for item in items {
            let id = self.next_id;
            self.next_id += 1;
            ids.push(id);
            self.items.push(ChecklistItem {
                id,
                text: item.text,
                status: item.status,
                reason: None,
                task: None,
            });
        }
        ids
    }

    /// Check `edit` against the rules, or refuse it whole with the reason.
    ///
    /// A disposition takes the item off the list; `canceled` needs a reason, because it is
    /// otherwise the cheapest way out of a commitment, and `completed` has the work as its
    /// evidence. A deferral needs a reason and may name the task it waits on. A reason or a task
    /// on any other state would describe nothing, so it is refused rather than dropped.
    ///
    /// A deferral states what the item waits on, so a new reason states it afresh and a task not
    /// named with it is dropped; a re-deferral that gives neither keeps both. That is what lets
    /// one call move an item off a task that has reported, and it is a rule about the call alone,
    /// so the replay reads the same list from the same calls.
    pub(crate) fn plan(&self, edit: ItemEdit) -> Result<PlannedEdit, String> {
        let (index, item) = self
            .items
            .iter()
            .enumerate()
            .find(|(_, item)| item.id == edit.id)
            .ok_or_else(|| {
                format!(
                    "no open item has id {}; call checklist_read for the ids",
                    edit.id
                )
            })?;
        let text = edit.text.as_deref().map(clean_text).transpose()?;
        let current = item.status;
        let word = edit.status.unwrap_or(match current {
            ChecklistStatus::Pending => StatusWord::Pending,
            ChecklistStatus::InProgress => StatusWord::InProgress,
            ChecklistStatus::Deferred => StatusWord::Deferred,
        });
        let change = match word.state() {
            None => {
                if word == StatusWord::Canceled {
                    clean_reason(edit.reason, word)?;
                } else if edit.reason.is_some() {
                    return Err("a `reason` belongs to `deferred` or `canceled`".to_string());
                }
                if edit.task.is_some() {
                    return Err("a `task` belongs to `deferred`".to_string());
                }
                Change::Remove(word)
            }
            Some(ChecklistStatus::Deferred) => {
                let task = match edit.task {
                    Some(task) => {
                        let task = task.trim().to_string();
                        if task.is_empty() {
                            return Err("`task` must name a background task".to_string());
                        }
                        Some(task)
                    }
                    None if edit.reason.is_none() && current == ChecklistStatus::Deferred => {
                        item.task.clone()
                    }
                    None => None,
                };
                let reason = match edit.reason {
                    Some(reason) => clean_reason(Some(reason), word)?,
                    None => item
                        .reason
                        .clone()
                        .filter(|_| current == ChecklistStatus::Deferred)
                        .ok_or_else(|| format!("`{}` needs a `reason`", word.name()))?,
                };
                Change::Keep {
                    status: ChecklistStatus::Deferred,
                    reason: Some(reason),
                    task,
                }
            }
            Some(status) => {
                if edit.reason.is_some() {
                    return Err("a `reason` belongs to `deferred` or `canceled`".to_string());
                }
                if edit.task.is_some() {
                    return Err("a `task` belongs to `deferred`".to_string());
                }
                Change::Keep {
                    status,
                    reason: None,
                    task: None,
                }
            }
        };
        Ok(PlannedEdit {
            index,
            change,
            text,
        })
    }

    /// Apply an edit [`Self::plan`] allowed, on the state it was planned against.
    pub(crate) fn apply(&mut self, planned: PlannedEdit) -> EditOutcome {
        let outcome = match planned.change {
            Change::Remove(word) => {
                self.items.remove(planned.index);
                return EditOutcome::Removed(word);
            }
            Change::Keep {
                status,
                reason,
                task,
            } => {
                if let Some(item) = self.items.get_mut(planned.index) {
                    item.status = status;
                    item.reason = reason;
                    item.task = task;
                }
                EditOutcome::Kept(status)
            }
        };
        if let Some(text) = planned.text
            && let Some(item) = self.items.get_mut(planned.index)
        {
            item.text = text;
        }
        outcome
    }

    /// Plan and apply `edit`, or refuse it whole with the reason, leaving the list untouched.
    pub(crate) fn edit(&mut self, edit: ItemEdit) -> Result<EditOutcome, String> {
        let planned = self.plan(edit)?;
        Ok(self.apply(planned))
    }

    /// Whether a surface showing `shown` has anything new to show in `self`: the items, not the
    /// counter, which moves without a visible change. The one question both announcers ask, the
    /// dispatcher after a round and the hydration that reads the list back.
    pub(crate) fn shows_the_same_items(&self, shown: &Self) -> bool {
        self.items == shown.items
    }

    /// The items that still bind the turn; see [`is_open`].
    pub(crate) fn open_items<'a>(&'a self, reported: &[ReportedTask]) -> Vec<&'a ChecklistItem> {
        self.items
            .iter()
            .filter(|item| is_open(item, reported))
            .collect()
    }
}

/// The list of one session, shared by handle between the `checklist_*` tools that edit it, the
/// turn loop that reads it at the end of a turn, and the frontend that draws it.
///
/// A `std` lock rather than a `tokio` one: the tool edits the state in place inside
/// [`Self::update`] with no `.await` in reach, and every other holder takes a copy. Poisoning is
/// recovered through [`crate::sync`] like every other `std` lock in the tree.
#[derive(Clone, Default)]
pub(crate) struct SharedChecklist {
    state: Arc<std::sync::RwLock<ChecklistState>>,
    /// Held by each `checklist_*` call for its whole run. The dispatcher runs the calls of one
    /// assistant message concurrently, and an edit that names a task awaits the store while one
    /// that does not finishes at once; the replay applies the recorded calls in the order the
    /// model wrote them, so the live list has to be built in that order too. A fair async lock
    /// taken first thing does it: the calls are polled in source order, so they queue in it.
    turn_order: Arc<tokio::sync::Mutex<()>>,
}

impl SharedChecklist {
    /// A copy of the current state.
    pub(crate) fn get(&self) -> ChecklistState {
        crate::sync::read(&self.state).clone()
    }

    /// The place in line a call takes before it reads or writes; see the field.
    pub(crate) async fn in_turn_order(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.turn_order.lock().await
    }

    /// Edit the state in place. One write lock spans the whole edit, so a reader never sees a
    /// half-applied one.
    pub(crate) fn update<R>(&self, edit: impl FnOnce(&mut ChecklistState) -> R) -> R {
        edit(&mut crate::sync::write(&self.state))
    }

    /// Replace the state whole, with what the conversation records.
    pub(crate) fn replace(&self, state: ChecklistState) {
        *crate::sync::write(&self.state) = state;
    }
}

/// One item as a line: the id, a tag in parentheses with the state in the word `checklist_edit`
/// takes and what a deferred item waits on, then the text. An item deferred on a task in
/// `reported` is tagged open again, with how the task ended and the reason it was deferred for,
/// because [`is_open`] holds the turn to it. Plain text for the model alone, in the tool echo, the
/// nudge and the compaction copy, so every list the model reads shows the item as the turn's end
/// holds it; the terminal rendering is `render::render_checklist`. The tag stands between the id
/// and the text so what Meka says about the item comes ahead of the words the model wrote, which
/// may say anything, and the id is delimited whatever the text opens with.
pub(crate) fn format_item(item: &ChecklistItem, reported: &[ReportedTask]) -> String {
    let tag = match item.status {
        ChecklistStatus::Pending | ChecklistStatus::InProgress => item.status.name().to_string(),
        ChecklistStatus::Deferred => match (reported_task(item, reported), &item.task) {
            (Some(task), _) => format!(
                "task {} {}, so this item is open again; was deferred: {}",
                short_task_id(&task.id),
                task.ended,
                reason_of(item)
            ),
            (None, Some(task)) => format!(
                "deferred until task {} reports: {}",
                short_task_id(task),
                reason_of(item)
            ),
            (None, None) => format!("deferred: {}", reason_of(item)),
        },
    };
    format!("- {} ({tag}): {}", item.id, item.text)
}

fn reason_of(item: &ChecklistItem) -> &str {
    item.reason.as_deref().unwrap_or_default()
}

/// The whole list as plain text, one [`format_item`] line per item.
pub(crate) fn format_checklist(state: &ChecklistState, reported: &[ReportedTask]) -> String {
    if state.items.is_empty() {
        return "(no open items)\n".to_string();
    }
    let mut output = String::new();
    for item in &state.items {
        output.push_str(&format_item(item, reported));
        output.push('\n');
    }
    output
}

#[cfg(test)]
mod tests;
