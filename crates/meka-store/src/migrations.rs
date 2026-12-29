//! The schema ledger: the only place in Meka that knows a previous version of the store existed.
//!
//! `AGENTS.md`'s "Schema and migrations" section states the four rules and what they buy. What
//! follows is what enforcing them looks like here.
//!
//! **Nothing outside this module may know that an older Meka existed.** No fallback reader for a
//! superseded shape, no `#[serde(alias)]` for a renamed field, no branch whose condition is "was
//! this row written by an older release". Every other reader assumes the current schema
//! unconditionally, and may do so because [`apply`] has already run by the time it sees the store.
//!
//! **A migration is frozen once any store has run it**, development stores included: `user_version`
//! is a positional index into this list, so removing an entry renumbers every entry after it, and a
//! store stamped between the hole and the new head skips a step it never ran and then stamps itself
//! current.
//!
//! **A migration may not call Meka's own code.** [`gates_become_kind_and_spec`] builds its JSON by
//! hand rather than through `Gate::spec`, because a borrowed function starts meaning something else
//! the day the gate types are refactored, years after the users it ran for could notice. It may
//! *receive* a fact it cannot work out: that is [`Context`], and a `String` cannot change meaning
//! under a frozen step the way a function can. [`sessions_name_their_provider`] needs the profile a
//! session with none recorded should adopt, and `config.toml` is the only place that knows.
//!
//! **A migration must be safe to run twice.** `user_version` lives in the file header, and `sqlite3
//! old.db .dump | sqlite3 new.db` drops it where plain `VACUUM` keeps it. Such a store is
//! classified by shape, which answers "fresh", "at the baseline", or "past the step that renamed
//! things", so every step after that point replays over data that already has it.
//! [`gates_become_kind_and_spec`] guards each `ADD COLUMN` on the column's absence and returns
//! early when `gate_command` is already gone; a plain `Step::Sql("ALTER TABLE … ADD COLUMN x")` in
//! that position fails with `duplicate column name` and refuses the store on every start.
//!
//! **A frozen step names objects by the names they had.**
//! [`user_turns_carry_their_context_as_a_block`] reads `messages.role`, which
//! [`names_follow_the_vocabulary`] later made `kind`, so replaying it over a renamed store fails on
//! `no such column`. That is why [`classify_by_shape`] classifies a store the rename has reached
//! past every step before it, by a marker the rename leaves, rather than at the baseline: the
//! replay rule is kept by never starting the replay, since editing the frozen step is not
//! available. A later step that renames or drops an object a frozen step names has to move the
//! floor to a marker of its own.
//!
//! What is *not* banned elsewhere: guards against hand-editing, corruption and bugs. Those name no
//! release and are equally true of a store created five minutes ago, so they stay where the data is
//! read. `gate_kind` and `gate_spec_json` must both be set or both be null; an unparseable
//! `gate_permission` fails closed.
//!
//! `PRAGMA user_version` is a 32-bit slot in the file header that SQLite reserves for applications
//! and never touches itself. It holds the number of migrations applied, so head is
//! `MIGRATIONS.len()`. It is transactional, so the DDL and the version bump commit or fail
//! together, and `VACUUM INTO` copies it. SQLite's own `PRAGMA schema_version` is an unrelated
//! internal DDL counter: not usable for this, and must not be written.

use meka_base::error::{MekaError, Result};

/// One step in the ledger. Append only: see the module docs on freezing.
struct Migration {
    /// Identifies the step in logs and in the frozen-prefix test. Never reused.
    name: &'static str,
    step: Step,
}

enum Step {
    /// Statements with no decisions in them.
    Sql(&'static str),
    /// A conversion SQL cannot express. Takes the transaction so it commits with everything else.
    Rust(fn(&rusqlite::Transaction<'_>) -> rusqlite::Result<()>),
    /// A conversion that also needs a fact only the caller can supply. See [`Context`].
    Contextual(fn(&rusqlite::Transaction<'_>, &Context) -> rusqlite::Result<()>),
}

/// Facts a migration cannot work out for itself, supplied by the caller.
///
/// This is the one loosening of the rule that a migration may not call Meka's own code, and the
/// line it draws is between *receiving* data and *calling* code to get it. `Gate::spec` can start
/// meaning something else the day the gate types are refactored, years after the stores it ran
/// against stopped being able to notice; a `String` cannot. So a migration may take one of these
/// and may not reach for a function.
///
/// **Append only, like the ledger itself.** A shipped step's inputs are part of what is frozen
/// about it: adding a field for a later step is additive and safe, but renaming or removing one
/// silently rewrites what an already-run step would do.
#[derive(Debug, Clone, Default)]
pub struct Context {
    /// The profile a session with no recorded one adopts, or empty when nothing resolves.
    ///
    /// Empty is not a sentinel the readers know about. No profile can be named `""` in a way that
    /// resolves, so an empty value lands on the same "recorded profile is not configured" refusal
    /// a deleted profile produces, which every reader already has to handle.
    pub(crate) default_provider: String,
    /// Why `default_provider` is empty, when it is: because nothing resolved, or because the
    /// caller could not read `config.toml` at all.
    ///
    /// The two are not the same answer and must not produce the same write. "Nothing resolved" is
    /// a fact about a config Meka read; "could not read it" is Meka knowing nothing, and
    /// stamping every existing session against no profile on the strength of a parse error is
    /// irreversible, since the step runs once and `user_version` moves with it. So a step that
    /// would act on the value refuses instead, which aborts the transaction and leaves the
    /// store exactly as it was for a later run with a readable config.
    ///
    /// A *separate* field rather than making `default_provider` an `Option`, because `Context` is
    /// append-only for the same reason the ledger is: a shipped step's inputs are part of what is
    /// frozen about it, and changing the type of one would silently rewrite what an already-run
    /// step would have done.
    pub(crate) config_unreadable: bool,
    /// The level a root session that recorded none adopts, spelled as `config.toml` spells
    /// it, or empty when the caller knows none. The file's default and not the run's, because the
    /// value is written once and read by every later process.
    ///
    /// Empty leaves such rows as they are, which is what the frozen 0.46 step did whatever the
    /// reason; [`root_rows_take_the_default_level_once_the_config_reads`] refuses instead when the
    /// reason is `config_unreadable` and there is a row to stamp, so the level is recorded on a
    /// later run that can read the file rather than never. A row with no level runs nothing under
    /// the scheduler, which is the safe direction, and the interactive hosts fall back to their
    /// own default when they read one.
    pub(crate) default_permission: String,
    /// Each http MCP server `config.toml` configures, by name, with the endpoint its stored
    /// credentials are presented to: its `url` with every `${VAR}` expanded, in the canonical
    /// form a stored credential records, or what this process's environment leaves unresolved
    /// in the `url`. Empty when the caller read no file.
    pub(crate) mcp_endpoints: Vec<(String, std::result::Result<String, String>)>,
    /// Each profile `config.toml` configures on a `chatgpt-subscription` account, by name, with
    /// the origin of the endpoint its requests went to. The one backend that asked for sealed
    /// reasoning before the origin was recorded, so what such a profile's turns sealed was sealed
    /// there. Empty when the caller read no file.
    pub(crate) chatgpt_origins: Vec<(String, String)>,
}

impl Context {
    /// What a caller that has resolved a profile hands over. `None` means none resolved.
    pub fn adopting(profile: Option<&str>) -> Self {
        Self {
            default_provider: profile.unwrap_or_default().to_string(),
            config_unreadable: false,
            default_permission: String::new(),
            mcp_endpoints: Vec::new(),
            chatgpt_origins: Vec::new(),
        }
    }

    /// The same, with the level a session that never recorded one adopts.
    pub fn starting_at(mut self, permission: &str) -> Self {
        self.default_permission = permission.to_string();
        self
    }

    /// The same, with the endpoint each configured MCP server's credentials are bound to.
    pub fn binding_mcp_credentials_to(
        mut self,
        endpoints: Vec<(String, std::result::Result<String, String>)>,
    ) -> Self {
        self.mcp_endpoints = endpoints;
        self
    }

    /// The same, with the endpoint each `chatgpt-subscription` profile's reasoning was sealed at.
    pub fn sealing_chatgpt_reasoning_at(mut self, origins: Vec<(String, String)>) -> Self {
        self.chatgpt_origins = origins;
        self
    }

    /// What a caller hands over when `config.toml` could not be parsed or read.
    ///
    /// Deliberately still openable: a store already at head runs no step that consults this, so the
    /// commands that exist to *repair* an unreadable config (`meka mcp remove`, `meka account
    /// remove`, `meka profile remove`, which edit the raw document through `toml_edit` and never
    /// parse it) keep working. Only a store that would actually adopt a profile, or stamp a level
    /// on a root row, is refused.
    pub fn on_unreadable_config() -> Self {
        Self {
            default_provider: String::new(),
            config_unreadable: true,
            default_permission: String::new(),
            mcp_endpoints: Vec::new(),
            chatgpt_origins: Vec::new(),
        }
    }
}

/// Every migration, in order. **Append only, and never edit a shipped entry**: users who already
/// ran it will not run it again, so an edit changes what new stores get and nothing else, which is
/// a divergence no test downstream of it can see. `the_ledger_is_append_only` fails the build on
/// any change to an entry any store has already run.
const MIGRATIONS: &[Migration] = &[
    Migration {
        name: "baseline_0_42",
        step: Step::Sql(BASELINE_0_42),
    },
    Migration {
        name: "gates_become_kind_and_spec",
        step: Step::Rust(gates_become_kind_and_spec),
    },
    Migration {
        name: "sessions_name_their_provider",
        step: Step::Contextual(sessions_name_their_provider),
    },
    Migration {
        name: "sessions_record_their_model_overrides",
        step: Step::Rust(sessions_record_their_model_overrides),
    },
    Migration {
        name: "mcp_credentials_hold_every_kind",
        step: Step::Rust(mcp_credentials_hold_every_kind),
    },
    Migration {
        name: "scheduled_jobs_forget_isolation",
        step: Step::Rust(scheduled_jobs_forget_isolation),
    },
    Migration {
        name: "sessions_forget_their_model_overrides",
        step: Step::Rust(sessions_forget_their_model_overrides),
    },
    Migration {
        name: "mcp_credentials_exist_on_every_store",
        step: Step::Rust(mcp_credentials_exist_on_every_store),
    },
    Migration {
        name: "background_tasks_announce_before_they_deliver",
        step: Step::Rust(background_tasks_announce_before_they_deliver),
    },
    // The screen's recall table was created by its own connection on every open, which made its
    // module a second owner of the schema. Every store that has run the screen already has it,
    // hence `IF NOT EXISTS`; one that has not gets it here, and the recall code assumes it.
    Migration {
        name: "prompt_history_is_in_the_ledger",
        step: Step::Sql(PROMPT_HISTORY_0_46),
    },
    // 0.46 split a provider profile into an account and a profile. A session names the profile,
    // as it always did; the column takes the word the rest of Meka now uses for it.
    Migration {
        name: "sessions_record_their_profile",
        step: Step::Rust(sessions_record_their_profile),
    },
    // A credential belongs to the account a login produced it for, which is the half of a
    // provider profile the credential was always keyed by.
    Migration {
        name: "credentials_belong_to_accounts",
        step: Step::Rust(credentials_belong_to_accounts),
    },
    // 0.46 replaced the `ask` level with an approvals switch beside the level. An `ask` session
    // becomes `none` with the switch on, which asks about every call as `ask` did; and a
    // root session that never recorded a level adopts the caller's default, so the scheduler
    // reads a level off every such row instead of falling back to the polling process's own.
    Migration {
        name: "sessions_carry_approvals",
        step: Step::Contextual(sessions_carry_approvals),
    },
    // 0.46 stores the per-turn context Meka injects as its own content block ahead of the words.
    Migration {
        name: "user_turns_carry_their_context_as_a_block",
        step: Step::Rust(user_turns_carry_their_context_as_a_block),
    },
    // 0.46 stores image bytes once, in `blobs`, and a message row references them by content hash.
    Migration {
        name: "images_live_in_blobs",
        step: Step::Rust(images_live_in_blobs),
    },
    // 0.46 names every column and index by one rule; the JSON held in two of them follows the
    // serde shapes the rest of Meka writes.
    Migration {
        name: "columns_follow_one_naming_rule",
        step: Step::Rust(columns_follow_one_naming_rule),
    },
    // 0.46 tags a thinking block's `opaque` object `type` in a `repair` row too, which the step
    // above passed over: it read each row as a list of blocks, and a repair is an envelope.
    Migration {
        name: "repair_rows_retag_their_thinking",
        step: Step::Rust(repair_rows_retag_their_thinking),
    },
    // The approvals step stamps a root row's level only when the caller could read `config.toml`,
    // and `user_version` moved past it either way, so a 0.46.0 launched against an unreadable
    // config left such a row without a level for good. This one refuses in that situation, as the
    // 0.44 step does for a profile, and stamps on the launch that can read the file.
    Migration {
        name: "root_rows_take_the_default_level_once_the_config_reads",
        step: Step::Contextual(root_rows_take_the_default_level_once_the_config_reads),
    },
    // The reader accepts one spelling of a task status, the American one Meka now writes; a task
    // stopped on request under an earlier Meka recorded the other.
    Migration {
        name: "background_tasks_spell_canceled_with_one_l",
        step: Step::Sql(BACKGROUND_TASKS_CANCELED),
    },
    // The session row records the occupancy the provider last measured, so a resume checks its
    // first turn against the real number rather than a byte estimate of the conversation.
    Migration {
        name: "sessions_record_their_context_tokens",
        step: Step::Rust(sessions_record_their_context_tokens),
    },
    // Every object takes the name the vocabulary gives it, and two leftovers go: the
    // `provider_credentials` view a frozen step kept for a replay, and a column nothing read.
    Migration {
        name: NAMES_FOLLOW_THE_VOCABULARY,
        step: Step::Rust(names_follow_the_vocabulary),
    },
    // A session has an inbox: messages from outside its turn, read by the running turn at a round
    // boundary or carried by the next one.
    Migration {
        name: "sessions_have_an_inbox",
        step: Step::Sql(INBOX_ITEMS),
    },
    // A resume starts at the session's last boundary row and the context block counts them, and
    // both ask by kind; without this the count reads every row the session ever wrote.
    Migration {
        name: "messages_are_indexed_by_kind",
        step: Step::Sql(MESSAGES_KIND_INDEX),
    },
    // 0.60 names the meta-tool that loads a deferred schema `tool_load`. The active tool set is
    // recovered each turn by scanning the conversation for that tool's calls by name, so a call
    // stored under the old name would silently drop every tool a session had loaded.
    Migration {
        name: "tool_use_blocks_call_tool_load",
        step: Step::Rust(tool_use_blocks_call_tool_load),
    },
    // 0.60 names every built-in `<noun>_<verb>` and splits `todo` into three; the calls, the
    // sub-agent specs and the finished tasks a store holds take the new names here.
    Migration {
        name: "tool_calls_take_their_class_first_names",
        step: Step::Rust(tool_calls_take_their_class_first_names),
    },
    // 0.60's names reach a scheduled job's gate too: a gate that calls a built-in by its old name
    // would otherwise be withheld as naming no tool.
    Migration {
        name: "gate_tools_take_their_class_first_names",
        step: Step::Rust(gate_tools_take_their_class_first_names),
    },
    // 0.64 lets a session be titled and pinned, and indexes the conversation's words for `meka
    // session search`.
    Migration {
        name: "sessions_take_a_title_a_pin_and_a_search_index",
        step: Step::Rust(sessions_take_a_title_a_pin_and_a_search_index),
    },
    // 0.64 folds every diacritic in both full-text indexes, so `viet` finds `Việt`.
    Migration {
        name: "search_indexes_fold_every_diacritic",
        step: Step::Sql(SEARCH_INDEXES_FOLD_EVERY_DIACRITIC),
    },
    // The subscription wire reports where a turn stands in its session, so a session numbers each
    // turn it opens. A session that already had turns numbers nothing, since nobody numbered
    // those, and this step is where that is decided.
    Migration {
        name: "sessions_number_their_turns",
        step: Step::Rust(sessions_number_their_turns),
    },
    // A turn is a row: when it began, who opened it, how it ended and what it spent, and every
    // message row a turn adds names it. A row written before this step names no turn.
    Migration {
        name: "turns_are_rows",
        step: Step::Rust(turns_are_rows),
    },
    // A backgrounded `agent_spawn` names the session it runs, so a client connects the task to
    // the sub-agent without parsing the task's words.
    Migration {
        name: "background_tasks_name_their_subagent",
        step: Step::Rust(background_tasks_name_their_subagent),
    },
    // 0.70 recovers the checklist by replaying the conversation from the last compaction
    // boundary, which therefore has to carry the list as it stood; a boundary written before the
    // list was recorded carries an empty one, which is what every list was then.
    Migration {
        name: "boundaries_carry_a_checklist_snapshot",
        step: Step::Rust(boundaries_carry_a_checklist_snapshot),
    },
    // 0.70 renames the three todo tools to the checklist tools; the calls a store holds and the
    // sub-agent specs that deny them take the new names here.
    Migration {
        name: "tool_calls_take_their_checklist_names",
        step: Step::Rust(tool_calls_take_their_checklist_names),
    },
    // 0.70 writes the nudge, the message the loop appends to send the model back to work, as a
    // block of its own, known by its shape; the rows older builds wrote as plain text take that
    // shape here, so a rewind, a label and every replay read them as nudges.
    Migration {
        name: "nudges_are_blocks",
        step: Step::Rust(nudges_are_blocks),
    },
    // 0.76 names a session's working directory and additional workspace directories on the row
    // as the wire and the spawn call name them, and every sub-agent spec takes the three scope
    // fields the spawn call has.
    Migration {
        name: "sessions_name_their_working_directory",
        step: Step::Rust(sessions_name_their_working_directory),
    },
    // 0.76 records what a sub-agent's shell and `web_fetch` may reach; a spec written before the
    // field held the host's network, which is what it takes here, while a spec that loses the
    // field later reads as `none`.
    Migration {
        name: "subagent_specs_name_their_network",
        step: Step::Rust(subagent_specs_name_their_network),
    },
    // 0.76 gives the text Meka wrote into a user message on another's behalf its own block, as a
    // nudge took one in 0.70: an inbox item, a scheduled job's fire and a background report.
    Migration {
        name: "inbox_items_fires_and_reports_are_blocks",
        step: Step::Rust(inbox_items_fires_and_reports_are_blocks),
    },
    // A repair's replacement messages hold the same blocks as the rows they replaced, and a
    // report names its tasks by their id lines alone.
    Migration {
        name: "repairs_take_the_relayed_blocks",
        step: Step::Rust(repairs_take_the_relayed_blocks),
    },
    Migration {
        name: "background_reports_name_only_their_tasks",
        step: Step::Rust(background_reports_name_only_their_tasks),
    },
    // 0.78 records why a canceled turn stopped beside how it ended, the word its `turn.canceled`
    // carries; a row closed before the column reads as canceled by nobody in particular.
    Migration {
        name: "turns_record_why_they_were_canceled",
        step: Step::Rust(turns_record_why_they_were_canceled),
    },
    // 0.78 records the profile that served a turn when it was not the session's own, one of its
    // `fallbacks`; a row closed before the column reads as served by the session's profile.
    Migration {
        name: "turns_record_the_profile_that_served_them",
        step: Step::Rust(turns_record_the_profile_that_served_them),
    },
    // 0.78 shows an inbox item why its last turn failed while it waits to be tried again.
    Migration {
        name: "inbox_items_remember_why_their_last_turn_failed",
        step: Step::Rust(inbox_items_remember_why_their_last_turn_failed),
    },
    // 0.78 records that error as the API's error object; a sentence a store of the same release
    // wrote under the step above is cleared, since a reader renders the object alone.
    Migration {
        name: "inbox_items_record_errors_as_objects",
        step: Step::Rust(inbox_items_record_errors_as_objects),
    },
    // 0.76 lets a spawn call state the servers and the tools a worker may see; a spec written
    // before the fields states neither, which the wire writes as `null` for a side left
    // unrestricted, and it takes that here, so a reader meets one shape.
    Migration {
        name: "subagent_specs_name_their_allow_lists",
        step: Step::Rust(subagent_specs_name_their_allow_lists),
    },
    // 0.83 lets a memory say how it loads, what it depends on, where it came from, when it was
    // last verified and when it expires. A row written before the columns loads by its priority,
    // since priority 0 was the inline band, and is verified as of its creation, since nothing
    // has verified it since.
    Migration {
        name: "memories_carry_load_references_source_verification_and_expiry",
        step: Step::Rust(memories_carry_load_references_source_verification_and_expiry),
    },
    // 0.84 lets a session open a project, a row of `projects`, and files a memory into the
    // global tier or the project's; a row written before the columns is on no project, as a
    // session with no profile is on none.
    Migration {
        name: "projects_are_rows_named_by_sessions_and_memories",
        step: Step::Rust(projects_are_rows_named_by_sessions_and_memories),
    },
    // 0.84 records on every compaction boundary what set the compaction going, which strategy
    // wrote the summary, the memories the checkpoint wrote and whether the recent turns were
    // kept, so a replay says what the live row said. A boundary written before the record is
    // given the commonest case, an automatic compaction at the ceiling written by the checkpoint
    // with no memories and the tail kept, since nothing in the store says otherwise; the upgrade
    // guide says so.
    Migration {
        name: "compact_boundaries_record_their_compaction",
        step: Step::Rust(compact_boundaries_record_their_compaction),
    },
    // 0.85 counts every write of an MCP server's credentials but a token refresh, per server and
    // past a clear, so a host serving the installation can tell a server whose credential changed
    // under it, whichever process wrote it. A server written before the table counts from zero.
    Migration {
        name: "mcp_credentials_count_their_writes",
        step: Step::Sql(
            "CREATE TABLE IF NOT EXISTS mcp_credential_generations (
                 server     TEXT PRIMARY KEY,
                 generation INTEGER NOT NULL
             )",
        ),
    },
    // 0.85 binds every MCP credential to the endpoint it was stored for, which a connect presents
    // it to alone. A credential stored before the column is bound to the URL its server is
    // configured with now, the one it has been presented to; one no server claims to none.
    Migration {
        name: "mcp_credentials_name_their_endpoint",
        step: Step::Contextual(mcp_credentials_name_their_endpoint),
    },
    // 0.86 writes an `unsign` row, which a build before it does not know and would drop on a
    // read, sending the thinking the row took away again. Nothing to convert: the step moves the
    // version, so an older build refuses the store rather than misreading it.
    Migration {
        name: "messages_record_unsigned_thinking",
        step: Step::Sql(""),
    },
    // 0.87 reads a cron job's pattern in the IANA zone the job names, and in the machine's own
    // zone when it names none, which is what every job written before the column means.
    Migration {
        name: "scheduled_jobs_name_their_zone",
        step: Step::Rust(scheduled_jobs_name_their_zone),
    },
    // 0.87 records on each sealed reasoning block the origin of the endpoint that sealed it, and
    // sends a block back to that endpoint alone. Only `chatgpt-subscription` asked for sealed
    // reasoning before, so a block a turn on such a profile wrote was sealed at its endpoint; any
    // other block records none, which sends it nowhere.
    Migration {
        name: "sealed_reasoning_names_its_endpoint",
        step: Step::Contextual(sealed_reasoning_names_its_endpoint),
    },
    // 0.87 writes a skill or an MCP prompt somebody invoked, and a resource an editor attached,
    // as blocks of their own, which a build before it does not know and would refuse to read.
    // Nothing to convert: a message written before keeps its words as text.
    Migration {
        name: "messages_hold_invocations_and_resources",
        step: Step::Sql(""),
    },
    // 0.87 links each copy a compaction that kept the recent turns writes after its boundary to
    // the row it copies, so every reader that shows history says those turns once, where they were
    // first said, and shows the copy once that row is gone. A copy written before the column is
    // linked by what it holds to the row before its boundary that holds the same.
    Migration {
        name: "messages_mark_the_copies_compactions_kept",
        step: Step::Rust(messages_mark_the_copies_compactions_kept),
    },
    // 0.87 copies a fork's or an import's rows in short transactions behind a session row marked
    // unfinished, which no listing shows until the copy is whole. Every row written before is
    // whole, which the column's default says.
    Migration {
        name: "sessions_mark_an_unfinished_copy",
        step: Step::Rust(sessions_mark_an_unfinished_copy),
    },
    // 0.88 records with a tool result what a screen draws of it beyond its words: how a command
    // ended, the change a call made and the checklist it left. A build before it does not know
    // the field and would drop it on a rewrite. Nothing to convert: a result written before
    // records nothing, which is what a result with nothing more to show records.
    Migration {
        name: "tool_results_record_what_screens_draw",
        step: Step::Sql(""),
    },
    // 0.88 records with a compaction boundary the rounds its checkpoint turn ran, which a screen
    // shows under the compaction's row and a build before it would drop on a rewrite. Nothing to
    // convert: a boundary written before records none, as one the summarizer wrote does.
    Migration {
        name: "compact_boundaries_record_their_checkpoint",
        step: Step::Sql(""),
    },
    // 0.88 requires every boundary to carry the rounds its checkpoint ran. A boundary written
    // before, the step above included, recorded none, which an empty list says.
    Migration {
        name: "compact_boundaries_record_an_empty_checkpoint",
        step: Step::Rust(compact_boundaries_record_an_empty_checkpoint),
    },
    // 0.88 records on every turn the permission level it ran under, which a screen draws its
    // prompt in. A turn written before is given the level the first of its user messages that
    // names one told the model, else the level its session is at, else `read`.
    Migration {
        name: "turns_record_their_permission_level",
        step: Step::Rust(turns_record_their_permission_level),
    },
    // 0.88 records with a compaction boundary the summary as it was written, which the screen and
    // an editor show of the compaction in place of the message the boundary carries, where
    // compaction writes its own sections after the summary. A boundary written before is given its
    // message's text up to the first of those sections.
    Migration {
        name: "compact_boundaries_record_their_written_summary",
        step: Step::Rust(compact_boundaries_record_their_written_summary),
    },
    // 0.89 calls the lines typed on the screen, which Up and Ctrl+R bring back, its recall, and
    // the table takes the word. A store that already has the new name keeps it, so a replay is a
    // no-op; `classify_by_shape` classifies such a store past this step, since
    // `prompt_history_is_in_the_ledger` names the old one.
    Migration {
        name: RECALL_ENTRIES_TAKE_THEIR_NAME,
        step: Step::Rust(recall_entries_take_their_name),
    },
    // 0.89: a copy a compaction kept says which turn said it and when, beside the turn that wrote
    // it and when, so it says so still once the turn sweep takes the row it copies.
    Migration {
        name: "kept_copies_say_where_they_were_said",
        step: Step::Rust(kept_copies_say_where_they_were_said),
    },
    // 0.89 names every problem `type` under `https://meka.bot/errors/`. An inbox item keeps the
    // error object it was last deferred or given up on for, which the API hands back as stored, so
    // one written before takes the new namespace.
    Migration {
        name: "inbox_errors_name_their_type_under_meka_bot",
        step: Step::Rust(inbox_errors_name_their_type_under_meka_bot),
    },
    // 0.91 records the task a call that went to the background runs as, and the sub-agent it
    // drives, with the call's result rather than only in the words it was answered with. A result
    // written before takes the task its words name, by its whole id and with the sub-agent it
    // links while its row is still there.
    Migration {
        name: "background_starts_record_their_task",
        step: Step::Rust(background_starts_record_their_task),
    },
    // 0.92 types what Meka wrote into a conversation as text: the notes it put in place of what
    // it removed, a compaction's summary, a call whose arguments did not parse, the caption ahead
    // of an image and a large output's reference. A row written before carries each as text,
    // read once here by the exact words each release wrote; a `user` row that held a note or a
    // summary becomes `user_blocks`.
    Migration {
        name: "meka_s_own_content_is_typed",
        step: Step::Rust(meka_s_own_content_is_typed),
    },
    // 0.92 records with each reply what its provider said about it beside its content: how it
    // stopped, the model, the profile and the usage. A reply written before has no record, which
    // is what the column holds for it.
    Migration {
        name: "messages_record_what_a_reply_returned",
        step: Step::Rust(messages_record_what_a_reply_returned),
    },
    // 0.92 records what a model returned as it returned it. A thinking block's text becomes the
    // one part it was: a summary under reasoning an endpoint sealed, reasoning otherwise. The
    // sentence Meka wrote into a reply that held nothing is taken out of the reply, which keeps
    // the stop it named in its record, as a turn's last reply keeps the stop its turn row
    // records. A `user` row becomes the `user_blocks` row of one text block every person's
    // message is now written as.
    Migration {
        name: "replies_are_recorded_as_returned",
        step: Step::Rust(replies_are_recorded_as_returned),
    },
    // 0.92 keeps the fields a provider puts on a message itself, beside its blocks: a Chat
    // Completions message's `reasoning_details`, `annotations` or `audio`. A message written
    // before has none, which the column holds for it.
    Migration {
        name: "messages_keep_their_own_fields",
        step: Step::Rust(messages_keep_their_own_fields),
    },
    // 0.92 keeps with a session's counters the tools it and its sub-agents have called, which the
    // Claude subscription names on every request. A session written before has none the column
    // knows of; the calls its conversation holds are recorded at its next turn.
    Migration {
        name: "sessions_record_the_tools_they_used",
        step: Step::Rust(sessions_record_the_tools_they_used),
    },
    // 0.93 records on the boundary of a compaction a person asked for whether they asked for a
    // verbatim tail, which a build before it does not know and would drop on a rewrite. Nothing to
    // convert: a boundary written before records no answer, and one that kept no recent turns
    // says so, as it did.
    Migration {
        name: "compact_boundaries_record_whether_a_tail_was_asked_for",
        step: Step::Sql(""),
    },
    // 0.93 counts an unanswered prompt a compaction kept alone as no recent turn kept, where 0.92
    // counted it as one. A boundary written before that kept nothing else says so, as one written
    // now does.
    Migration {
        name: "compact_boundaries_count_a_lone_prompt_as_no_recent_turn",
        step: Step::Rust(compact_boundaries_count_a_lone_prompt_as_no_recent_turn),
    },
    // 0.94 records a turn that failed over the output cap its profile states under an error type
    // of its own, which a build before it cannot read and drops. Nothing to convert: a turn that
    // failed that way before recorded a context overflow.
    Migration {
        name: "turns_record_an_output_cap_too_large",
        step: Step::Sql(""),
    },
    // 0.95 records a turn or a compaction that failed because a login must be redone as the
    // refusal's fields, which each surface words with its own remedy, a turn's in a column a build
    // before it does not know. Its development builds recorded the shell's sentence, which takes
    // the refusal it names; 0.94 recorded such a failure as the provider's, which stays as it is.
    Migration {
        name: "failures_keep_their_refusal_typed",
        step: Step::Rust(failures_keep_their_refusal_typed),
    },
    // 0.95 calls what a session schedules a schedule, and the table and its indexes take the
    // word, as a `scheduled` block's field naming its schedule does. A store that already has the
    // new name keeps it, so a replay is a no-op; `classify_by_shape` classifies such a store past
    // this step, since the frozen steps before it name the old table.
    Migration {
        name: SCHEDULES_TAKE_THEIR_NAME,
        step: Step::Rust(schedules_take_their_name),
    },
    // 0.95 puts a schedule's fire in its session's inbox, and an item says whose fire it is and
    // what the fire is: the schedule, the gate's output, how many occurrences it stands for, when
    // the first was due and when the last fired. Nothing to convert: every item written before is
    // a message somebody sent, which names no schedule.
    Migration {
        name: "inbox_items_name_their_schedule",
        step: Step::Rust(inbox_items_name_their_schedule),
    },
    // 0.97 records a turn or a compaction that failed because its account was renamed or removed
    // while in use as a refusal of its own, which a build before it cannot read. Nothing to
    // convert: no build before it ended a turn that way.
    Migration {
        name: "failures_record_an_account_gone_while_in_use",
        step: Step::Sql(""),
    },
    // 0.97 holds a session's working directory and its workspace directories in the canonical
    // spelling each was accepted in, and leaves out one that no longer resolves to it. 0.96's
    // screen and one-shot recorded the process directory as the shell spelled it, which on Windows
    // keeps the case typed, a short name and a mapped or `subst` drive, and its ACP recorded an
    // editor's additional directories as sent: each that resolves takes its canonical spelling,
    // and one that does not, or that passes through a link, is left as recorded.
    Migration {
        name: "recorded_directories_take_their_canonical_spelling",
        step: Step::Rust(recorded_directories_take_their_canonical_spelling),
    },
    // 0.97 records with an OAuth credential the scopes its issuer says the token carries, which a
    // Claude subscription's refresh builds its `scope` from and a build before it would drop on a
    // rewrite. Nothing to convert: a credential stored before records none, as one whose issuer
    // states none does.
    Migration {
        name: "oauth_credentials_record_their_scopes",
        step: Step::Sql(""),
    },
    // 0.97 reads a session's recorded answers only whole, every flag its client was given, as a
    // row it writes holds them. A row written before 0.78 has no `answers_prompts_on_return` and
    // one before 0.85 no `supports_elicitation`; each flag a row lacks takes the value the 0.96
    // reader gave it.
    Migration {
        name: "session_answers_name_every_flag",
        step: Step::Rust(session_answers_name_every_flag),
    },
    // 0.97 reads a sub-agent's spec only whole, every term its spawn set, as a spec it writes
    // holds them. Each term a spec lacks takes the value the 0.96 reader gave it. `network` and
    // the two allow-lists are not among them: their own steps gave every spec those.
    Migration {
        name: "subagent_specs_name_every_term",
        step: Step::Rust(subagent_specs_name_every_term),
    },
    // 0.97 reads an image a request budget redacted only with its `item`, `null` for an input
    // image block. A redaction that names none takes `null`, as the 0.96 reader gave it.
    Migration {
        name: "redacted_images_name_their_item",
        step: Step::Rust(redacted_images_name_their_item),
    },
    // 0.97 reads a tool gate only with its `arguments`. A gate that names none takes `null`, as
    // the 0.96 reader gave it, which is what its tool was called with.
    Migration {
        name: "tool_gates_name_their_arguments",
        step: Step::Rust(tool_gates_name_their_arguments),
    },
    // 0.98 records the signature Gemini returns for a thought as a kind of opaque reasoning of its
    // own, which a build before it cannot read. Nothing to convert: no build before it held a
    // thought signature.
    Migration {
        name: "thinking_blocks_record_a_thought_signature",
        step: Step::Sql(""),
    },
    // 0.100 records what a provider says about a reply's stop for a person to read as the stop's
    // `explanation`, which a build before it drops. A reply recorded before holds the sentence
    // where its wire left it: Claude's inside the `stop_details` its stop kept, a generateContent
    // candidate's `finishMessage` among the message's own fields, and a blocked prompt's inside
    // the `promptFeedback` its response kept. Each stop takes its explanation from there, and a
    // `finishMessage` moves into the stop's details, where 0.100 keeps one: a reply's own row,
    // and each round a compaction's record keeps. A repair's copy of a message has no stop to
    // take a `finishMessage`, and keeps it.
    Migration {
        name: "stops_record_their_explanation",
        step: Step::Rust(stops_record_their_explanation),
    },
];

/// The explanation `stated` holds, as the wires read one from 0.100 on: a string with something
/// in it, without the whitespace around it.
fn explanation_0_100(stated: Option<&serde_json::Value>) -> Option<String> {
    stated
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|explanation| !explanation.is_empty())
        .map(str::to_string)
}

/// Whether `stop` is one the generateContent wire recorded: its word is a `finishReason` or a
/// `blockReason`, an upper-case enum name, where Chat Completions, the other wire that keeps
/// fields of the message's own, states a lower-case `finish_reason`.
fn is_generate_content_stop_0_100(stop: &serde_json::Map<String, serde_json::Value>) -> bool {
    stop.get("word")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|word| {
            !word.is_empty()
                && word
                    .chars()
                    .all(|character| character.is_ascii_uppercase() || character == '_')
        })
}

/// A reply's record, and the fields of its message's own, as 0.100 writes them: the stop's
/// details take the `finishMessage` a generateContent candidate carried among the message's
/// fields, and a stop that names no explanation takes the one its provider gave, Claude's from
/// the `stop_details` the stop kept, a candidate's from its `finishMessage`, a blocked prompt's
/// from the `promptFeedback` its response kept. `false` when nothing changed.
fn explain_stop_0_100(
    reply: &mut serde_json::Value,
    message_fields: Option<&mut serde_json::Value>,
) -> bool {
    let blocked = reply
        .get("provider_fields")
        .and_then(|fields| fields.get("promptFeedback"))
        .and_then(|feedback| feedback.get("blockReasonMessage"))
        .cloned();
    let Some(stop) = reply
        .get_mut("stop")
        .and_then(serde_json::Value::as_object_mut)
    else {
        return false;
    };
    let from_google = is_generate_content_stop_0_100(stop);
    let mut changed = false;
    // Taken only when the stop's details can hold it, so no shape leaves it in neither place.
    let takes_message = from_google && stop.get("details").is_none_or(serde_json::Value::is_object);
    let finish_message = message_fields
        .and_then(serde_json::Value::as_object_mut)
        .filter(|fields| {
            takes_message
                && fields
                    .get("finishMessage")
                    .is_some_and(|message| !message.is_null())
        })
        .and_then(|fields| fields.shift_remove("finishMessage"));
    if let Some(message) = &finish_message {
        let details = stop
            .entry("details")
            .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));
        if let Some(details) = details.as_object_mut() {
            details.insert("finishMessage".to_string(), message.clone());
        }
        changed = true;
    }
    if stop.contains_key("explanation") {
        return changed;
    }
    let explanation = explanation_0_100(
        stop.get("details")
            .and_then(|details| details.get("stop_details"))
            .and_then(|stated| stated.get("explanation")),
    )
    .or_else(|| explanation_0_100(finish_message.as_ref()))
    .or_else(|| explanation_0_100(blocked.as_ref()).filter(|_| from_google));
    if let Some(explanation) = explanation {
        stop.insert("explanation".to_string(), explanation.into());
        changed = true;
    }
    changed
}

/// A round a compaction's record keeps, a message with its reply's record beside its own fields,
/// as 0.100 writes it; see [`explain_stop_0_100`]. `false` when nothing changed.
fn explain_round_0_100(round: &mut serde_json::Map<String, serde_json::Value>) -> bool {
    // A copy, so the record and the message's fields, two keys of one object, are held at once.
    let Some(mut reply) = round.get("reply").filter(|reply| !reply.is_null()).cloned() else {
        return false;
    };
    if !explain_stop_0_100(&mut reply, round.get_mut("provider_fields")) {
        return false;
    }
    // A message whose last field the stop took has none of its own, which a round leaves out.
    if round
        .get("provider_fields")
        .and_then(serde_json::Value::as_object)
        .is_some_and(serde_json::Map::is_empty)
    {
        round.shift_remove("provider_fields");
    }
    round.insert("reply".to_string(), reply);
    true
}

/// Every round `value` holds as 0.100 writes it, wherever it sits: the checkpoint's and the
/// summarizer's rounds in a compaction's record, on a boundary or on one that failed. A
/// message's blocks are not descended into, since a call's arguments are the model's data.
/// Reports whether anything changed.
fn explain_rounds_0_100(value: &mut serde_json::Value) -> bool {
    match value {
        serde_json::Value::Object(object) => {
            if object.contains_key("role") && object.contains_key("content") {
                return explain_round_0_100(object);
            }
            let mut changed = false;
            for child in object.values_mut() {
                changed |= explain_rounds_0_100(child);
            }
            changed
        }
        serde_json::Value::Array(items) => {
            let mut changed = false;
            for item in items {
                changed |= explain_rounds_0_100(item);
            }
            changed
        }
        _ => false,
    }
}

/// See the ledger entry. Only a row that changes is written, so a replay writes nothing: a stop
/// that names its explanation keeps it, and a `finishMessage` the stop took is no longer among
/// the message's fields.
fn stops_record_their_explanation(transaction: &rusqlite::Transaction<'_>) -> rusqlite::Result<()> {
    let rows: Vec<(i64, String, Option<String>)> = {
        let mut statement = transaction.prepare(
            "SELECT id, reply, provider_fields FROM messages \
             WHERE reply IS NOT NULL \
               AND (instr(reply, '\"stop_details\"') > 0 \
                 OR instr(reply, '\"promptFeedback\"') > 0 \
                 OR instr(provider_fields, '\"finishMessage\"') > 0)",
        )?;
        let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    let encoded = |value: &serde_json::Value| {
        serde_json::to_string(value)
            .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))
    };
    for (id, reply, message_fields) in rows {
        let Ok(mut record) = serde_json::from_str::<serde_json::Value>(&reply) else {
            continue;
        };
        let held = message_fields
            .as_deref()
            .and_then(|fields| serde_json::from_str::<serde_json::Value>(fields).ok());
        let mut fields = held.clone();
        if !explain_stop_0_100(&mut record, fields.as_mut()) {
            continue;
        }
        if fields == held {
            transaction.execute(
                "UPDATE messages SET reply = ?1 WHERE id = ?2",
                rusqlite::params![encoded(&record)?, id],
            )?;
            continue;
        }
        // A message whose last field the stop took has none of its own, which the column holds
        // as no value.
        let left = fields
            .filter(|fields| fields.as_object().is_some_and(|left| !left.is_empty()))
            .map(|fields| encoded(&fields))
            .transpose()?;
        transaction.execute(
            "UPDATE messages SET reply = ?1, provider_fields = ?2 WHERE id = ?3",
            rusqlite::params![encoded(&record)?, left, id],
        )?;
    }
    let compactions: Vec<(i64, String)> = {
        let mut statement = transaction.prepare(
            "SELECT id, content FROM messages \
             WHERE kind IN ('compact_boundary', 'compaction_failed') \
               AND (instr(content, '\"stop_details\"') > 0 \
                 OR instr(content, '\"promptFeedback\"') > 0 \
                 OR instr(content, '\"finishMessage\"') > 0)",
        )?;
        let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    for (id, content) in compactions {
        let Ok(mut event) = serde_json::from_str::<serde_json::Value>(&content) else {
            continue;
        };
        if explain_rounds_0_100(&mut event) {
            transaction.execute(
                "UPDATE messages SET content = ?1 WHERE id = ?2",
                rusqlite::params![encoded(&event)?, id],
            )?;
        }
    }
    Ok(())
}

/// What a session's recorded answers say of a flag they lack: the value the 0.96 reader gave it,
/// a `#[serde(default)]` on the whole record, under which a client that declared nothing could
/// answer approvals and nothing else.
fn answers_absent_0_97() -> [(&'static str, bool); 4] {
    [
        ("supports_reasoning_stream", false),
        ("supports_permission_prompts", true),
        ("answers_prompts_on_return", false),
        ("supports_elicitation", false),
    ]
}

/// A session's answers, held as a JSON string, with every flag of [`answers_absent_0_97`] they
/// lack. `None` when nothing changed, or when the string is no JSON object, which the reader
/// refuses as it is.
fn answers_0_97_in_json(answers: &str) -> Option<String> {
    let mut value: serde_json::Value = serde_json::from_str(answers).ok()?;
    let object = value.as_object_mut()?;
    let mut changed = false;
    for (flag, absent) in answers_absent_0_97() {
        if !object.contains_key(flag) {
            object.insert(flag.to_string(), serde_json::Value::Bool(absent));
            changed = true;
        }
    }
    if !changed {
        return None;
    }
    serde_json::to_string(&value).ok()
}

/// See the ledger entry. Only a row lacking a flag is written, so a replay writes nothing.
fn session_answers_name_every_flag(
    transaction: &rusqlite::Transaction<'_>,
) -> rusqlite::Result<()> {
    let rows: Vec<(String, String)> = {
        let mut statement = transaction.prepare(
            "SELECT id, capabilities_json FROM sessions WHERE capabilities_json IS NOT NULL",
        )?;
        let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    for (id, answers) in rows {
        if let Some(whole) = answers_0_97_in_json(&answers) {
            transaction.execute(
                "UPDATE sessions SET capabilities_json = ?1 WHERE id = ?2",
                rusqlite::params![whole, id],
            )?;
        }
    }
    Ok(())
}

/// What a sub-agent's spec says of a term it lacks: the value the 0.96 reader gave it, a
/// `#[serde(default)]` on each. `permission` has none and is no term to fill, and `network` and
/// the allow-lists are named by the steps that gave every spec them.
fn spec_terms_absent_0_97() -> [(&'static str, serde_json::Value); 8] {
    [
        ("enabled_permissions", serde_json::json!([])),
        ("denied_servers", serde_json::json!([])),
        ("denied_tools", serde_json::json!([])),
        ("memory", serde_json::json!("none")),
        ("instructions", serde_json::json!("none")),
        ("inherited_scratchpad", serde_json::json!([])),
        ("remaining_depth", serde_json::json!(0)),
        ("absolute_depth", serde_json::json!(0)),
    ]
}

/// A sub-agent's spec, held as a JSON string, with every term of [`spec_terms_absent_0_97`] it
/// lacks. `None` when nothing changed, or when the string is no JSON object, which the reader
/// refuses as it is.
fn spec_terms_0_97_in_spec(spec: &str) -> Option<String> {
    let mut value: serde_json::Value = serde_json::from_str(spec).ok()?;
    let object = value.as_object_mut()?;
    let mut changed = false;
    for (term, absent) in spec_terms_absent_0_97() {
        if !object.contains_key(term) {
            object.insert(term.to_string(), absent);
            changed = true;
        }
    }
    if !changed {
        return None;
    }
    serde_json::to_string(&value).ok()
}

/// See the ledger entry. Only a spec lacking a term is written, so a replay writes nothing.
fn subagent_specs_name_every_term(transaction: &rusqlite::Transaction<'_>) -> rusqlite::Result<()> {
    let specs: Vec<(String, String)> = {
        let mut statement = transaction.prepare(
            "SELECT id, subagent_spec_json FROM sessions WHERE subagent_spec_json IS NOT NULL",
        )?;
        let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    for (id, spec) in specs {
        if let Some(whole) = spec_terms_0_97_in_spec(&spec) {
            transaction.execute(
                "UPDATE sessions SET subagent_spec_json = ?1 WHERE id = ?2",
                rusqlite::params![whole, id],
            )?;
        }
    }
    Ok(())
}

/// Give every image a `Redact` event names an `item`, `null` where it names none, reporting
/// whether anything changed. Any other event is left alone.
fn redacted_items_0_97(event: &mut serde_json::Value) -> bool {
    let Some(images) = event
        .get_mut("Redact")
        .and_then(|redact| redact.get_mut("images"))
        .and_then(serde_json::Value::as_array_mut)
    else {
        return false;
    };
    let mut changed = false;
    for image in images
        .iter_mut()
        .filter_map(serde_json::Value::as_object_mut)
    {
        if !image.contains_key("item") {
            image.insert("item".to_string(), serde_json::Value::Null);
            changed = true;
        }
    }
    changed
}

/// See the ledger entry. Only a row whose redaction lacks an `item` is written, so a replay writes
/// nothing.
fn redacted_images_name_their_item(
    transaction: &rusqlite::Transaction<'_>,
) -> rusqlite::Result<()> {
    let rows: Vec<(i64, String)> = {
        let mut statement =
            transaction.prepare("SELECT id, content FROM messages WHERE kind = 'redact'")?;
        let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    for (id, content) in rows {
        let Ok(mut event) = serde_json::from_str::<serde_json::Value>(&content) else {
            continue;
        };
        if !redacted_items_0_97(&mut event) {
            continue;
        }
        let encoded = serde_json::to_string(&event)
            .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
        transaction.execute(
            "UPDATE messages SET content = ?1 WHERE id = ?2",
            rusqlite::params![encoded, id],
        )?;
    }
    Ok(())
}

/// A tool gate's spec, held as a JSON string, with `arguments` where its tool names none. `None`
/// when nothing changed, or when the string is no tool gate's.
fn gate_arguments_0_97_in_spec(spec: &str) -> Option<String> {
    let mut value: serde_json::Value = serde_json::from_str(spec).ok()?;
    let tool = value.get_mut("tool")?.as_object_mut()?;
    if tool.contains_key("arguments") {
        return None;
    }
    tool.insert("arguments".to_string(), serde_json::Value::Null);
    serde_json::to_string(&value).ok()
}

/// See the ledger entry. Only a gate lacking its arguments is written, so a replay writes nothing.
fn tool_gates_name_their_arguments(
    transaction: &rusqlite::Transaction<'_>,
) -> rusqlite::Result<()> {
    // A store an earlier build left without the gate columns has no gates to name.
    if !table_has_column(transaction, "schedules", "gate_kind")?
        || !table_has_column(transaction, "schedules", "gate_spec_json")?
    {
        return Ok(());
    }
    let rows: Vec<(String, String)> = {
        let mut statement = transaction.prepare(
            "SELECT id, gate_spec_json FROM schedules \
             WHERE gate_kind = 'tool' AND gate_spec_json IS NOT NULL",
        )?;
        let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    for (id, spec) in rows {
        if let Some(whole) = gate_arguments_0_97_in_spec(&spec) {
            transaction.execute(
                "UPDATE schedules SET gate_spec_json = ?1 WHERE id = ?2",
                rusqlite::params![whole, id],
            )?;
        }
    }
    Ok(())
}

/// See the ledger entry. A sub-agent's spec is left as it is: the scope it records is judged again
/// by every follow-up that hands it back, which holds each directory to the spelling recorded and
/// refuses one that resolves elsewhere now. Safe to replay: a canonical spelling resolves to
/// itself, so a second run writes nothing.
fn recorded_directories_take_their_canonical_spelling(
    transaction: &rusqlite::Transaction<'_>,
) -> rusqlite::Result<()> {
    let rows: Vec<(String, Option<String>, Option<String>)> = {
        let mut statement = transaction.prepare(
            "SELECT id, working_directory, additional_workspace_directories_json FROM sessions \
             WHERE working_directory IS NOT NULL \
                OR additional_workspace_directories_json IS NOT NULL",
        )?;
        let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    // Resolved once a spelling: the rows of one tree, and the sessions of one project, name the
    // same directories, and a directory on a network share can take seconds to answer.
    let mut known = std::collections::HashMap::new();
    for (id, working_directory, roots) in rows {
        let directory = working_directory
            .as_deref()
            .and_then(|recorded| canonical_spelling_0_97(recorded, &mut known));
        let roots = roots.as_deref().and_then(|roots| {
            let mut roots = serde_json::from_str::<serde_json::Value>(roots).ok()?;
            let mut changed = false;
            for root in roots.as_array_mut()? {
                if let Some(canonical) = root
                    .as_str()
                    .and_then(|recorded| canonical_spelling_0_97(recorded, &mut known))
                {
                    *root = serde_json::Value::String(canonical);
                    changed = true;
                }
            }
            changed.then(|| roots.to_string())
        });
        if directory.is_some() || roots.is_some() {
            transaction.execute(
                "UPDATE sessions SET \
                     working_directory = COALESCE(?1, working_directory), \
                     additional_workspace_directories_json = \
                         COALESCE(?2, additional_workspace_directories_json) \
                 WHERE id = ?3",
                rusqlite::params![directory, roots, id],
            )?;
        }
    }
    Ok(())
}

/// The canonical spelling of the directory `recorded` names where it is another, as 0.97 records
/// one: what `canonicalize` answers, without the `\\?\` Windows puts ahead of a drive path. None
/// for a spelling that is canonical already, for one that names no directory now, which is left
/// as recorded, for one that is not absolute, which names a directory only beside the process
/// that wrote it, for one whose canonical spelling is not text, which a column cannot hold, and
/// for one that passes through a link ([`passes_through_a_link_0_97`]). `known` holds what each
/// spelling resolved to.
fn canonical_spelling_0_97(
    recorded: &str,
    known: &mut std::collections::HashMap<String, Option<String>>,
) -> Option<String> {
    if let Some(found) = known.get(recorded) {
        return found.clone();
    }
    let path = std::path::Path::new(recorded);
    let found = path
        .is_absolute()
        .then(|| std::fs::canonicalize(path).ok())
        .flatten()
        .filter(|canonical| canonical.is_dir())
        .map(without_verbatim_prefix_0_97)
        .and_then(|canonical| canonical.into_os_string().into_string().ok())
        .filter(|canonical| canonical != recorded)
        // Asked last, of a spelling that is not its own canonical one alone: each directory above
        // it is a question to the filesystem.
        .filter(|_| !passes_through_a_link_0_97(path));
    known.insert(recorded.to_string(), found.clone());
    found
}

/// Whether `path` or a directory above it is a link, a Windows junction among them. Where such a
/// spelling leads is the link's to say, and the link can have been made since the spelling was
/// recorded, by a command the session ran among others: taking where it leads now would record a
/// directory nobody named. Left as recorded, 0.97 leaves it out of the workspace with a warning
/// until it is named again, as it does a link made from here on.
///
/// Asked of the path's components, not of its spelling: a link's name followed by a separator or by
/// `.` asks the filesystem for the directory the link leads to, and would pass for no link.
fn passes_through_a_link_0_97(path: &std::path::Path) -> bool {
    let named: std::path::PathBuf = path.components().collect();
    named.ancestors().any(|part| {
        std::fs::symlink_metadata(part).is_ok_and(|metadata| metadata.file_type().is_symlink())
    })
}

/// `path` without the verbatim prefix Windows' `canonicalize` puts ahead of a drive path
/// (`\\?\C:\ws` is `C:\ws`) or a share's (`\\?\UNC\server\share\ws` is `\\server\share\ws`),
/// rebuilt from its components, the drive's letter as text and the rest as they are; any other path
/// as it is. 0.97 records a directory in that spelling.
fn without_verbatim_prefix_0_97(path: std::path::PathBuf) -> std::path::PathBuf {
    #[cfg(windows)]
    {
        use std::path::{Component, Prefix};
        let mut components = path.components();
        let designator = match components.next() {
            Some(Component::Prefix(prefix)) => match prefix.kind() {
                Prefix::VerbatimDisk(letter) => {
                    Some(std::ffi::OsString::from(format!("{}:", letter as char)))
                }
                Prefix::VerbatimUNC(server, share) => {
                    let mut designator = std::ffi::OsString::from(r"\\");
                    designator.push(server);
                    designator.push(r"\");
                    designator.push(share);
                    Some(designator)
                }
                _ => None,
            },
            _ => None,
        };
        if let Some(designator) = designator {
            let mut rebuilt = std::path::PathBuf::from(designator);
            rebuilt.extend(components);
            return rebuilt;
        }
    }
    path
}

/// `inbox_items.schedule_id`, `gate_output`, `occurrences`, `due_at` and `fired_at`, nullable, and
/// the index a schedule's waiting fire is found by. Each column is guarded on the column set for
/// the reason the module docs give, and the index is created only where it is absent.
fn inbox_items_name_their_schedule(
    transaction: &rusqlite::Transaction<'_>,
) -> rusqlite::Result<()> {
    for (column, kind) in [
        ("schedule_id", "TEXT"),
        ("gate_output", "TEXT"),
        ("occurrences", "INTEGER"),
        ("due_at", "TEXT"),
        ("fired_at", "TEXT"),
    ] {
        if !table_has_column(transaction, "inbox_items", column)? {
            transaction.execute_batch(&format!(
                "ALTER TABLE inbox_items ADD COLUMN {column} {kind}"
            ))?;
        }
    }
    transaction.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_inbox_items_schedule_id ON inbox_items(schedule_id) \
         WHERE schedule_id IS NOT NULL",
    )
}

/// See the ledger entry. Safe to replay: the table is renamed only while it has the old name and
/// not the new, an index is dropped only by its old name and created only where it is absent, and
/// a block is converted only while it names its schedule by the old field.
fn schedules_take_their_name(transaction: &rusqlite::Transaction<'_>) -> rusqlite::Result<()> {
    let tables: Vec<String> = transaction
        .prepare(
            "SELECT name FROM sqlite_master WHERE type = 'table' \
             AND name IN ('scheduled_jobs', 'schedules')",
        )?
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    if tables.iter().any(|name| name == "scheduled_jobs")
        && !tables.iter().any(|name| name == "schedules")
    {
        transaction.execute_batch("ALTER TABLE scheduled_jobs RENAME TO schedules")?;
    }
    transaction.execute_batch(
        "DROP INDEX IF EXISTS idx_scheduled_jobs_next_fire_at;
         CREATE INDEX IF NOT EXISTS idx_schedules_next_fire_at ON schedules(next_fire_at);
         DROP INDEX IF EXISTS idx_scheduled_jobs_session_id;
         CREATE INDEX IF NOT EXISTS idx_schedules_session_id ON schedules(session_id);",
    )?;
    let encode = |value: &serde_json::Value| {
        serde_json::to_string(value)
            .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))
    };
    let (old, _) = SCHEDULE_ID_FIELDS_0_95;
    // Every kind a block is stored under: a message's blocks as the row's content, and the
    // messages a repair, a compaction's boundary and a failed compaction carry inside theirs.
    let rows: Vec<(i64, String)> = transaction
        .prepare(
            "SELECT id, content FROM messages \
             WHERE kind IN ('user_blocks', 'tool_results', 'assistant', 'repair', \
             'compact_boundary', 'compaction_failed') AND instr(content, ?1) > 0",
        )?
        .query_map([format!("\"{old}\"")], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    for (id, content) in rows {
        let Ok(mut value) = serde_json::from_str::<serde_json::Value>(&content) else {
            continue;
        };
        let changed = match value.as_array_mut() {
            Some(blocks) => name_schedule_ids_in_blocks_0_95(blocks),
            None => name_schedule_ids_0_95(&mut value),
        };
        if changed {
            transaction.execute(
                "UPDATE messages SET content = ?1 WHERE id = ?2",
                rusqlite::params![encode(&value)?, id],
            )?;
        }
    }
    Ok(())
}

/// The field a `scheduled` block named its schedule by before 0.95, and the one it names it by
/// from [`schedules_take_their_name`].
const SCHEDULE_ID_FIELDS_0_95: (&str, &str) = ("job_id", "schedule_id");

/// A `scheduled` block names its schedule by the new field of [`SCHEDULE_ID_FIELDS_0_95`] where it
/// named it by the old. Reports whether it changed.
fn name_schedule_id_0_95(block: &mut serde_json::Value) -> bool {
    let (old, new) = SCHEDULE_ID_FIELDS_0_95;
    let Some(block) = block.as_object_mut() else {
        return false;
    };
    if block.get("type").and_then(serde_json::Value::as_str) != Some("scheduled")
        || block.contains_key(new)
    {
        return false;
    }
    let Some(id) = block.remove(old) else {
        return false;
    };
    block.insert(new.to_string(), id);
    true
}

/// [`name_schedule_id_0_95`] over each of `blocks`. Reports whether any changed.
fn name_schedule_ids_in_blocks_0_95(blocks: &mut [serde_json::Value]) -> bool {
    let mut changed = false;
    for block in blocks {
        changed |= name_schedule_id_0_95(block);
    }
    changed
}

/// [`name_schedule_id_0_95`] over the blocks of every message `value` holds, wherever it sits: a
/// repair's messages, a boundary's summary and the rounds its record keeps, a failed compaction's,
/// an archive's events. A message's blocks are not descended into, since a call's arguments are
/// the model's data. Reports whether anything changed.
fn name_schedule_ids_0_95(value: &mut serde_json::Value) -> bool {
    match value {
        serde_json::Value::Object(object) => {
            if object.contains_key("role")
                && let Some(blocks) = object
                    .get_mut("content")
                    .and_then(serde_json::Value::as_array_mut)
            {
                return name_schedule_ids_in_blocks_0_95(blocks);
            }
            let mut changed = false;
            for child in object.values_mut() {
                changed |= name_schedule_ids_0_95(child);
            }
            changed
        }
        serde_json::Value::Array(items) => {
            let mut changed = false;
            for item in items {
                changed |= name_schedule_ids_0_95(item);
            }
            changed
        }
        _ => false,
    }
}

/// The blocks [`schedules_take_their_name`] converts, in every session of an archive written
/// before it.
fn name_schedule_ids_in_archive_0_95(document: &mut serde_json::Value) {
    let Some(sessions) = document
        .get_mut("sessions")
        .and_then(|sessions| sessions.as_array_mut())
    else {
        return;
    };
    for session in sessions {
        if let Some(events) = session.get_mut("events") {
            name_schedule_ids_0_95(events);
        }
    }
}

/// `turns.refusal`, nullable: the refusal a turn that failed on one ended on, as JSON, in place of
/// `detail`. A turn's `detail` and a failed compaction's `error` holding
/// [`SPENT_LOGIN_SENTENCE_0_95_DEVELOPMENT`] take the refusal it names instead. The column is
/// guarded on the column set for the reason the module docs give, and a replay finds no sentence
/// left to convert.
fn failures_keep_their_refusal_typed(
    transaction: &rusqlite::Transaction<'_>,
) -> rusqlite::Result<()> {
    if !table_has_column(transaction, "turns", "refusal")? {
        transaction.execute_batch("ALTER TABLE turns ADD COLUMN refusal TEXT")?;
    }
    let encode = |value: &serde_json::Value| {
        serde_json::to_string(value)
            .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))
    };
    let (opening, ..) = SPENT_LOGIN_SENTENCE_0_95_DEVELOPMENT;
    let turns: Vec<(String, String)> = transaction
        .prepare("SELECT id, detail FROM turns WHERE instr(detail, ?1) = 1")?
        .query_map([opening], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    for (id, detail) in turns {
        if let Some(account) = spent_login_account_0_95(&detail) {
            transaction.execute(
                "UPDATE turns SET detail = NULL, refusal = ?1 WHERE id = ?2",
                rusqlite::params![encode(&spent_login_refusal_0_95(account))?, id],
            )?;
        }
    }
    let failures: Vec<(i64, String)> = transaction
        .prepare("SELECT id, content FROM messages WHERE kind = 'compaction_failed'")?
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    for (id, content) in failures {
        let Ok(mut event) = serde_json::from_str::<serde_json::Value>(&content) else {
            continue;
        };
        if type_spent_login_0_95(&mut event) {
            transaction.execute(
                "UPDATE messages SET content = ?1 WHERE id = ?2",
                rusqlite::params![encode(&event)?, id],
            )?;
        }
    }
    Ok(())
}

/// How 0.95's development builds recorded a login that must be redone where a turn or a
/// compaction failed on one: the shell's sentence, around the account's name, which it gives
/// twice.
const SPENT_LOGIN_SENTENCE_0_95_DEVELOPMENT: (&str, &str, &str) = (
    "account '",
    "' must sign in again; run `meka account login ",
    "`",
);

/// The account `sentence` names, when it is [`SPENT_LOGIN_SENTENCE_0_95_DEVELOPMENT`]. The name is
/// read by its length, so one holding a quote, a backtick or the sentence's own words is read
/// whole.
fn spent_login_account_0_95(sentence: &str) -> Option<&str> {
    let (opening, middle, closing) = SPENT_LOGIN_SENTENCE_0_95_DEVELOPMENT;
    let named = sentence.strip_prefix(opening)?.strip_suffix(closing)?;
    let account = named.get(..named.len().checked_sub(middle.len())? / 2)?;
    (named.strip_prefix(account)?.strip_prefix(middle)? == account).then_some(account)
}

/// The refusal a spent login on `account` is recorded as, as `turns.refusal` and a failed
/// compaction's `error` hold it.
fn spent_login_refusal_0_95(account: &str) -> serde_json::Value {
    serde_json::json!({"refusal": "account_login_spent", "account": account})
}

/// A `CompactionFailed` event's `error` takes the refusal it names when it is
/// [`SPENT_LOGIN_SENTENCE_0_95_DEVELOPMENT`]. Reports whether it changed.
fn type_spent_login_0_95(event: &mut serde_json::Value) -> bool {
    let Some(error) = event
        .get_mut("CompactionFailed")
        .and_then(|failure| failure.get_mut("error"))
    else {
        return false;
    };
    let Some(refusal) = error
        .as_str()
        .and_then(spent_login_account_0_95)
        .map(spent_login_refusal_0_95)
    else {
        return false;
    };
    *error = refusal;
    true
}

/// See the ledger entry. Safe to replay: a `user` row and a thinking block's text exist only
/// before their conversion, a reply's sentence is taken out of a reply of no other words, and a
/// record is written only where there is none. A turn row's `end_turn` is not copied: 0.91 wrote
/// it for an answer and for every stop it had no class for alike, so it says nothing of the reply.
fn replies_are_recorded_as_returned(
    transaction: &rusqlite::Transaction<'_>,
) -> rusqlite::Result<()> {
    let encode = |value: &serde_json::Value| {
        serde_json::to_string(value)
            .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))
    };
    let users: Vec<(i64, String)> = transaction
        .prepare("SELECT id, content FROM messages WHERE kind = 'user'")?
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    for (id, content) in users {
        let blocks = serde_json::json!([{"type": "text", "text": content}]);
        transaction.execute(
            "UPDATE messages SET kind = 'user_blocks', content = ?1 WHERE id = ?2",
            rusqlite::params![encode(&blocks)?, id],
        )?;
    }
    // Only the rows holding what the step converts: a thinking block, or a sentence of Meka's.
    let rows: Vec<(i64, String, String, Option<String>)> = transaction
        .prepare(
            "SELECT id, kind, content, reply FROM messages \
             WHERE kind IN ('assistant', 'repair', 'compact_boundary') \
             AND (content LIKE '%\"thinking\"%' OR content LIKE '%[The model %')",
        )?
        .query_map([], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    for (id, kind, content, reply) in rows {
        let Ok(mut value) = serde_json::from_str::<serde_json::Value>(&content) else {
            continue;
        };
        let mut stops = Vec::new();
        let changed = if kind == "assistant" {
            match value.as_array_mut() {
                Some(blocks) => record_reply_as_returned_0_91(blocks, &mut stops),
                None => false,
            }
        } else {
            record_replies_as_returned_0_91(&mut value, &mut stops)
        };
        if changed {
            transaction.execute(
                "UPDATE messages SET content = ?1 WHERE id = ?2",
                rusqlite::params![encode(&value)?, id],
            )?;
        }
        if kind == "assistant"
            && reply.is_none()
            && let Some(Some(stop)) = stops.first()
        {
            let record = serde_json::json!({ "stop": stop });
            transaction.execute(
                "UPDATE messages SET reply = ?1 WHERE id = ?2",
                rusqlite::params![encode(&record)?, id],
            )?;
        }
    }
    // A turn's last reply ended the turn, so it stopped as the turn's row records. A copy a
    // compaction kept is not where the reply was said. One ordered pass finds each turn's last
    // reply, since nothing indexes a row's turn.
    let endings: std::collections::HashMap<String, String> = transaction
        .prepare(
            "SELECT id, stop_reason FROM turns WHERE status = 'succeeded' \
             AND stop_reason IN ('max_tokens', 'refusal')",
        )?
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let mut last_replies: std::collections::HashMap<String, i64> = std::collections::HashMap::new();
    if !endings.is_empty() {
        let mut statement = transaction.prepare(
            "SELECT id, turn_id FROM messages WHERE kind = 'assistant' AND turn_id IS NOT NULL \
             AND copy_of IS NULL AND said_at IS NULL ORDER BY id",
        )?;
        let replies = statement.query_map([], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })?;
        for reply in replies {
            let (id, turn_id) = reply?;
            if endings.contains_key(&turn_id) {
                last_replies.insert(turn_id, id);
            }
        }
    }
    for (turn_id, id) in last_replies {
        let Some(stop_reason) = endings.get(&turn_id) else {
            continue;
        };
        let record = serde_json::json!({"stop": {"reason": stop_reason}});
        transaction.execute(
            "UPDATE messages SET reply = ?1 WHERE id = ?2 AND reply IS NULL",
            rusqlite::params![encode(&record)?, id],
        )?;
    }
    // A copy a compaction kept stands for its row, and is the record once the row is swept.
    transaction.execute_batch(
        "UPDATE messages SET reply = \
         (SELECT original.reply FROM messages AS original WHERE original.id = messages.copy_of) \
         WHERE copy_of IS NOT NULL AND reply IS NULL",
    )?;
    Ok(())
}

/// The class this release gives a stop word 0.91 had none for, which 0.91 named in the sentence it
/// wrote in place of the reply: the words each wire's driver classes, frozen here.
fn stop_class_0_91(word: &str) -> &'static str {
    match word {
        "end_turn" | "stop" | "stop_sequence" | "completed" => "end_turn",
        "tool_use" | "tool_calls" => "tool_use",
        "max_tokens" | "length" | "max_output_tokens" => "max_tokens",
        "model_context_window_exceeded" => "context_window",
        "refusal" => "refusal",
        "content_filter" => "content_filter",
        _ => "unknown",
    }
}

/// The sentences 0.91 and every release before it wrote into a reply that held no words and no
/// call, in place of the reply, each with the class of the stop it named: a refusal, a cut at the
/// output limit, and any other stop, which it did not name.
const EMPTY_REPLY_SENTENCES_0_91: [(&str, Option<&str>); 3] = [
    (
        "[The model declined to respond to this request.]",
        Some("refusal"),
    ),
    (
        "[The model reached its output limit before producing a response.]",
        Some("max_tokens"),
    ),
    ("[The model returned an empty response.]", None),
];

/// How the sentence for a stop Meka had no class for opened and closed around the provider's word.
const UNNAMED_STOP_SENTENCE_0_91: (&str, &str) = (
    "[The model returned an empty response (stop reason: ",
    ").]",
);

/// Record every message `value` holds as it was returned, wherever it sits: a repair's messages,
/// a boundary's summary and the checkpoint rounds its record keeps, an archive's events; see
/// [`record_reply_as_returned_0_91`]. `stops` gains each reply's sentence's stop, in order.
/// Reports whether anything changed.
fn record_replies_as_returned_0_91(
    value: &mut serde_json::Value,
    stops: &mut Vec<Option<serde_json::Value>>,
) -> bool {
    match value {
        serde_json::Value::Object(object) => {
            let role = object
                .get("role")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string);
            if let Some(role) = role
                && let Some(blocks) = object
                    .get_mut("content")
                    .and_then(serde_json::Value::as_array_mut)
            {
                return role == "assistant" && record_reply_as_returned_0_91(blocks, stops);
            }
            let mut changed = false;
            for child in object.values_mut() {
                changed |= record_replies_as_returned_0_91(child, stops);
            }
            changed
        }
        serde_json::Value::Array(items) => {
            let mut changed = false;
            for item in items {
                changed |= record_replies_as_returned_0_91(item, stops);
            }
            changed
        }
        _ => false,
    }
}

/// A reply's blocks as returned: each thinking block's text the one part it was, and the sentence
/// Meka wrote in place of a reply of no words and no call taken out. Pushes onto `stops` the stop
/// the sentence named, as a record states it: its class, and the provider's word for a stop Meka
/// had no class for; `None` for the sentence that named none. Reports whether anything changed.
fn record_reply_as_returned_0_91(
    blocks: &mut Vec<serde_json::Value>,
    stops: &mut Vec<Option<serde_json::Value>>,
) -> bool {
    let mut changed = false;
    for block in blocks.iter_mut() {
        if block.get("type").and_then(serde_json::Value::as_str) != Some("thinking") {
            continue;
        }
        let Some(object) = block.as_object_mut() else {
            continue;
        };
        let Some(thinking) = object.remove("thinking") else {
            continue;
        };
        let text = thinking.as_str().unwrap_or_default().to_string();
        let sealed = object
            .get("opaque")
            .and_then(|opaque| opaque.get("type"))
            .and_then(serde_json::Value::as_str)
            == Some("sealed");
        let kind = if sealed { "summary" } else { "reasoning" };
        let parts = if text.is_empty() {
            serde_json::json!([])
        } else {
            serde_json::json!([{"kind": kind, "text": text}])
        };
        object.insert("parts".to_string(), parts);
        changed = true;
    }
    let calls = blocks
        .iter()
        .any(|block| block.get("type").and_then(serde_json::Value::as_str) == Some("tool_use"));
    let worded: Vec<usize> = blocks
        .iter()
        .enumerate()
        .filter(|(_, block)| {
            text_of_0_91(block).is_some_and(|text| !text.trim().is_empty())
                || block.get("type").and_then(serde_json::Value::as_str) == Some("refusal")
        })
        .map(|(index, _)| index)
        .collect();
    if !calls
        && let [index] = worded.as_slice()
        && let Some(text) = blocks.get(*index).and_then(text_of_0_91)
    {
        let (opening, closing) = UNNAMED_STOP_SENTENCE_0_91;
        let stop = match EMPTY_REPLY_SENTENCES_0_91
            .iter()
            .find(|(sentence, _)| *sentence == text.as_str())
        {
            Some((_, class)) => Some(class.map(|class| serde_json::json!({"reason": class}))),
            None => text
                .strip_prefix(opening)
                .and_then(|rest| rest.strip_suffix(closing))
                .map(|word| {
                    Some(serde_json::json!({"reason": stop_class_0_91(word), "word": word}))
                }),
        };
        if let Some(stop) = stop {
            blocks.remove(*index);
            stops.push(stop);
            changed = true;
        }
    }
    changed
}

/// The column a session's tools are kept in. Safe to replay: the column is added once.
fn sessions_record_the_tools_they_used(
    transaction: &rusqlite::Transaction<'_>,
) -> rusqlite::Result<()> {
    if !table_has_column(transaction, "sessions", "tools_used")? {
        transaction.execute_batch(
            "ALTER TABLE sessions ADD COLUMN tools_used TEXT NOT NULL DEFAULT '[]'",
        )?;
    }
    Ok(())
}

/// Every `compact_boundary` row whose compaction kept an unanswered prompt alone says it kept no
/// recent turns; see [`boundaries_that_kept_a_lone_prompt_0_93`]. Safe to replay: a boundary that
/// says so already is left as it is.
fn compact_boundaries_count_a_lone_prompt_as_no_recent_turn(
    transaction: &rusqlite::Transaction<'_>,
) -> rusqlite::Result<()> {
    let sessions: Vec<String> = transaction
        .prepare("SELECT DISTINCT session_id FROM messages WHERE kind = 'compact_boundary'")?
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut rows_of = transaction.prepare(
        "SELECT id, kind, content, copy_of IS NOT NULL OR said_at IS NOT NULL, created_at, \
         turn_id FROM messages WHERE session_id = ?1 ORDER BY id",
    )?;
    let mut rewrite = transaction.prepare("UPDATE messages SET content = ?1 WHERE id = ?2")?;
    for session in sessions {
        let rows: Vec<(i64, String, String, bool, String, Option<String>)> = rows_of
            .query_map([&session], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            })?
            .collect::<rusqlite::Result<_>>()?;
        let facts: Vec<RowFacts093<'_>> = rows
            .iter()
            .map(|(_, kind, _, copy, created_at, turn_id)| {
                (
                    kind == "compact_boundary",
                    *copy,
                    kind == "user_blocks",
                    created_at.as_str(),
                    turn_id.as_deref(),
                )
            })
            .collect();
        for at in boundaries_that_kept_a_lone_prompt_0_93(&facts) {
            let Some((id, _, content, ..)) = rows.get(at) else {
                continue;
            };
            let Ok(mut event) = serde_json::from_str::<serde_json::Value>(content) else {
                continue;
            };
            if !count_a_lone_prompt_as_no_recent_turn_0_93(&mut event) {
                continue;
            }
            let encoded = match serde_json::to_string(&event) {
                Ok(encoded) => encoded,
                Err(error) => {
                    return Err(rusqlite::Error::ToSqlConversionFailure(Box::new(error)));
                }
            };
            rewrite.execute(rusqlite::params![encoded, id])?;
        }
    }
    Ok(())
}

/// What [`boundaries_that_kept_a_lone_prompt_0_93`] reads of a row: whether it is a compaction's
/// boundary, whether it is a copy a compaction kept (one linked to its row, or one that says where
/// it was said), whether it is a prompt, and the time and turn it was written under.
type RowFacts093<'a> = (bool, bool, bool, &'a str, Option<&'a str>);

/// The boundaries, by position, whose compaction kept a prompt and nothing else: an unanswered
/// prompt kept alone, which 0.92 counted as recent turns kept and 0.93 counts as none. A
/// compaction writes what it keeps right after its boundary, in the one write that gives them all
/// the boundary's time and turn, so what it kept is every row after the boundary that is a copy or
/// shares that write. A copy no step could link to its row still shares it, so a boundary is
/// counted only where that is one prompt. One reading serves the ledger step and the archive door.
fn boundaries_that_kept_a_lone_prompt_0_93(rows: &[RowFacts093<'_>]) -> Vec<usize> {
    rows.iter()
        .enumerate()
        .filter(|(_, (boundary, ..))| *boundary)
        .filter_map(|(at, (_, _, _, written_at, written_in))| {
            let kept: Vec<&RowFacts093<'_>> = rows
                .get(at + 1..)
                .unwrap_or_default()
                .iter()
                .take_while(|(boundary, copy, _, row_at, row_turn)| {
                    !*boundary && (*copy || (row_at == written_at && row_turn == written_in))
                })
                .collect();
            matches!(kept.as_slice(), [(_, _, true, ..)]).then_some(at)
        })
        .collect()
}

/// Say on a `CompactBoundary` event that it kept no recent turns, where it says it kept some, and
/// report whether it changed.
fn count_a_lone_prompt_as_no_recent_turn_0_93(event: &mut serde_json::Value) -> bool {
    let Some(boundary) = event
        .get_mut("CompactBoundary")
        .and_then(serde_json::Value::as_object_mut)
    else {
        return false;
    };
    if boundary.get("kept_recent") != Some(&serde_json::Value::Bool(true)) {
        return false;
    }
    boundary.insert("kept_recent".to_string(), serde_json::Value::Bool(false));
    true
}

/// The column a message's own fields are kept in. Safe to replay: the column is added once.
fn messages_keep_their_own_fields(transaction: &rusqlite::Transaction<'_>) -> rusqlite::Result<()> {
    if !table_has_column(transaction, "messages", "provider_fields")? {
        transaction.execute_batch("ALTER TABLE messages ADD COLUMN provider_fields TEXT")?;
    }
    Ok(())
}

/// The column a reply's record is kept in. Safe to replay: the column is added once.
fn messages_record_what_a_reply_returned(
    transaction: &rusqlite::Transaction<'_>,
) -> rusqlite::Result<()> {
    if !table_has_column(transaction, "messages", "reply")? {
        transaction.execute_batch("ALTER TABLE messages ADD COLUMN reply TEXT")?;
    }
    Ok(())
}

/// The column that marks a session whose copy is unfinished. Safe to replay: the column is added
/// once.
fn sessions_mark_an_unfinished_copy(
    transaction: &rusqlite::Transaction<'_>,
) -> rusqlite::Result<()> {
    if !table_has_column(transaction, "sessions", "incomplete")? {
        transaction.execute_batch(
            "ALTER TABLE sessions ADD COLUMN incomplete INTEGER NOT NULL DEFAULT 0",
        )?;
    }
    Ok(())
}

/// The column that links a copy a compaction kept to the row it copies, the index the turn sweep
/// finds a row's copies by, and every copy written before the column, linked by
/// [`kept_copies_0_87`] over the rows of each session a compaction ran on. A copy whose row is
/// gone, or holds something else, stays unlinked and reads as a row of its own. Safe to replay: the
/// links are made only by the run that adds the column, so a replay over a store whose sweep has
/// since taken a copy's row leaves that copy standing on its own.
fn messages_mark_the_copies_compactions_kept(
    transaction: &rusqlite::Transaction<'_>,
) -> rusqlite::Result<()> {
    let linking = !table_has_column(transaction, "messages", "copy_of")?;
    if linking {
        transaction.execute_batch("ALTER TABLE messages ADD COLUMN copy_of INTEGER")?;
    }
    transaction.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_messages_copies ON messages(copy_of) \
         WHERE copy_of IS NOT NULL",
    )?;
    if !linking {
        return Ok(());
    }
    let sessions: Vec<String> = transaction
        .prepare("SELECT DISTINCT session_id FROM messages WHERE kind = 'compact_boundary'")?
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut rows_of = transaction.prepare(
        "SELECT id, kind, content, created_at, turn_id FROM messages WHERE session_id = ?1 \
         ORDER BY id",
    )?;
    let mut link = transaction.prepare("UPDATE messages SET copy_of = ?2 WHERE id = ?1")?;
    for session in sessions {
        let rows: Vec<(i64, String, String, String, Option<String>)> = rows_of
            .query_map([&session], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            })?
            .collect::<rusqlite::Result<_>>()?;
        let facts: Vec<RowFacts087<'_, (&str, &str)>> = rows
            .iter()
            .map(|(_, kind, content, created_at, turn_id)| {
                (
                    kind == "compact_boundary",
                    matches!(
                        kind.as_str(),
                        "user" | "user_blocks" | "assistant" | "tool_results"
                    ),
                    created_at.as_str(),
                    turn_id.as_deref(),
                    (kind.as_str(), content.as_str()),
                )
            })
            .collect();
        for (copy, original) in kept_copies_0_87(&facts) {
            if let (Some((copy, ..)), Some((original, ..))) = (rows.get(copy), rows.get(original)) {
                link.execute([copy, original])?;
            }
        }
    }
    Ok(())
}

/// What [`kept_copies_0_87`] reads of a row: whether it is a compaction's boundary, whether it is a
/// message, the time and the turn it was written under, and what it holds.
type RowFacts087<'a, K> = (bool, bool, &'a str, Option<&'a str>, K);

/// The copies a log's compactions kept, each with the row it copies, by position: the messages
/// right after a boundary that a compaction wrote in the one write it made of the boundary and
/// them, which gave every row of it the boundary's time and turn and which no later row shares;
/// paired with the messages between the boundary before and its own by the alignment that pairs
/// the most of them with rows holding what they hold, in order, each with the latest row it can. A
/// copy no row matches is left out. One reading serves the ledger step and the archive door.
/// Copies written before 0.42, which saved each row on its own with its own time, are not found
/// and stay rows of their own.
fn kept_copies_0_87<K: PartialEq>(rows: &[RowFacts087<'_, K>]) -> Vec<(usize, usize)> {
    let mut links = Vec::new();
    let mut floor = 0;
    let mut index = 0;
    while let Some((boundary, _, at, turn, _)) = rows.get(index) {
        if !boundary {
            index += 1;
            continue;
        }
        let first = index + 1;
        let mut end = first;
        while let Some((false, true, copy_at, copy_turn, _)) = rows.get(end) {
            if copy_at != at || copy_turn != turn {
                break;
            }
            end += 1;
        }
        let pool: Vec<usize> = (floor..index)
            .filter(|position| rows.get(*position).is_some_and(|(_, message, ..)| *message))
            .collect();
        let held = |position: &usize| rows.get(*position).map(|(.., held)| held);
        let copies: Vec<Option<&K>> = (first..end).map(|position| held(&position)).collect();
        let originals: Vec<Option<&K>> = pool.iter().map(held).collect();
        for (offset, paired) in aligned_0_87(&copies, &originals).into_iter().enumerate() {
            if let Some(original) = paired.and_then(|paired| pool.get(paired)) {
                links.push((first + offset, *original));
            }
        }
        floor = first;
        index = end;
    }
    links
}

/// For each of `copies`, the position in `rows` it pairs with in the longest alignment that keeps
/// both orders, each pairing with the latest row it can, or `None`.
fn aligned_0_87<K: PartialEq>(copies: &[Option<&K>], rows: &[Option<&K>]) -> Vec<Option<usize>> {
    let width = rows.len() + 1;
    let mut longest = vec![0_u32; (copies.len() + 1) * width];
    let at = |longest: &[u32], i: usize, j: usize| longest.get(i * width + j).copied().unwrap_or(0);
    let pairs = |i: usize, j: usize| matches!((copies.get(i), rows.get(j)), (Some(Some(copy)), Some(Some(row))) if copy == row);
    for i in 0..copies.len() {
        for j in 0..rows.len() {
            let value = if pairs(i, j) {
                at(&longest, i, j) + 1
            } else {
                at(&longest, i, j + 1).max(at(&longest, i + 1, j))
            };
            if let Some(cell) = longest.get_mut((i + 1) * width + j + 1) {
                *cell = value;
            }
        }
    }
    let mut paired = vec![None; copies.len()];
    let (mut i, mut j) = (copies.len(), rows.len());
    while i > 0 && j > 0 {
        if pairs(i - 1, j - 1) && at(&longest, i, j) == at(&longest, i - 1, j - 1) + 1 {
            if let Some(slot) = paired.get_mut(i - 1) {
                *slot = Some(j - 1);
            }
            i -= 1;
            j -= 1;
        } else if at(&longest, i, j - 1) >= at(&longest, i - 1, j) {
            j -= 1;
        } else {
            i -= 1;
        }
    }
    paired
}

/// Name `origin` on every sealed reasoning block under `value` that names none, at any depth, and
/// report whether any did. One walk serves the ledger step and the archive door, the two places an
/// older shape is converted.
fn name_sealed_origin_0_87(value: &mut serde_json::Value, origin: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::Object(fields) => {
            let mut changed = false;
            let kind = fields
                .get("type")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string);
            if kind.as_deref() == Some("thinking")
                && let Some(serde_json::Value::Object(opaque)) = fields.get_mut("opaque")
                && opaque.get("type").and_then(serde_json::Value::as_str) == Some("sealed")
                && !opaque.contains_key("origin")
            {
                opaque.insert("origin".to_string(), origin.clone());
                changed = true;
            }
            // A tool call's arguments are what the model sent, whatever shape they take.
            for (key, nested) in fields.iter_mut() {
                if kind.as_deref() == Some("tool_use") && key == "input" {
                    continue;
                }
                changed |= name_sealed_origin_0_87(nested, origin);
            }
            changed
        }
        serde_json::Value::Array(items) => {
            let mut changed = false;
            for item in items {
                changed |= name_sealed_origin_0_87(item, origin);
            }
            changed
        }
        _ => false,
    }
}

/// 0.87: every sealed reasoning block names the origin of the endpoint that sealed it: the origin
/// `context` gives for the profile that served the block's turn, the turn's own when it records
/// one and else its session's, or `null`. Refused, aborting the transaction, while a block is to
/// be named and the caller could not read `config.toml`, so the naming is made on a later run that
/// can rather than to nothing. Safe to replay: a block that names an origin, `null` included, is
/// left alone.
fn sealed_reasoning_names_its_endpoint(
    transaction: &rusqlite::Transaction<'_>,
    context: &Context,
) -> rusqlite::Result<()> {
    let rows: Vec<(i64, String, Option<String>)> = {
        let mut statement = transaction.prepare(
            "SELECT m.id, m.content, COALESCE(t.profile, s.profile)
             FROM messages m
             JOIN sessions s ON s.id = m.session_id
             LEFT JOIN turns t ON t.id = m.turn_id
             WHERE m.content LIKE '%\"sealed\"%'",
        )?;
        let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    let mut updates = Vec::new();
    for (id, content, profile) in rows {
        let Ok(mut value) = serde_json::from_str::<serde_json::Value>(&content) else {
            continue;
        };
        let origin = profile
            .and_then(|profile| {
                context
                    .chatgpt_origins
                    .iter()
                    .find(|(name, _)| *name == profile)
                    .map(|(_, origin)| serde_json::Value::String(origin.clone()))
            })
            .unwrap_or(serde_json::Value::Null);
        if name_sealed_origin_0_87(&mut value, &origin) {
            updates.push((id, value.to_string()));
        }
    }
    if updates.is_empty() {
        return Ok(());
    }
    if context.config_unreadable {
        // `InvalidParameterName` for the reason the 0.44 step gives.
        return Err(rusqlite::Error::InvalidParameterName(format!(
            "cannot record where {count} message(s)' sealed reasoning was sealed while \
             config.toml cannot be read; fix the file and start Meka again",
            count = updates.len()
        )));
    }
    for (id, content) in updates {
        transaction.execute(
            "UPDATE messages SET content = ?1 WHERE id = ?2",
            rusqlite::params![content, id],
        )?;
    }
    Ok(())
}

/// 0.87: a cron job may name the zone its pattern is read in. `NULL` is the machine's zone, which
/// is every existing job's meaning. Safe to replay: a column that exists is left alone.
fn scheduled_jobs_name_their_zone(transaction: &rusqlite::Transaction<'_>) -> rusqlite::Result<()> {
    let exists: bool = transaction.query_row(
        "SELECT EXISTS (SELECT 1 FROM pragma_table_info('scheduled_jobs') WHERE name = 'timezone')",
        [],
        |row| row.get(0),
    )?;
    if !exists {
        transaction.execute_batch("ALTER TABLE scheduled_jobs ADD COLUMN timezone TEXT")?;
    }
    Ok(())
}

/// The position of the last turn a session opened, beside the eight cumulative counters: `NULL`
/// in both for a session that numbers nothing, zero in both for one numbering from its next turn.
/// A row with turns behind it takes `NULL`, which no reader could work out for itself once the
/// column exists, so it is settled here; a row without turns and every row inserted from now on
/// takes the column's default. Safe to replay: a column that exists is left alone, along with the
/// rows it already settled.
fn sessions_number_their_turns(transaction: &rusqlite::Transaction<'_>) -> rusqlite::Result<()> {
    let mut added = false;
    for column in ["prompt_index", "turn_index"] {
        if !table_has_column(transaction, "sessions", column)? {
            transaction.execute_batch(&format!(
                "ALTER TABLE sessions ADD COLUMN {column} INTEGER DEFAULT 0"
            ))?;
            added = true;
        }
    }
    if added {
        transaction.execute_batch(
            "UPDATE sessions SET prompt_index = NULL, turn_index = NULL WHERE turns > 0",
        )?;
    }
    Ok(())
}

/// The turns table, and the column every message row names its turn in. Safe to replay: the
/// table is created only if absent, and a column that exists is left alone.
const TURNS_ARE_ROWS: &str = "
    CREATE TABLE IF NOT EXISTS turns (
        id                          TEXT PRIMARY KEY,
        session_id                  TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
        source                      TEXT NOT NULL,
        started_at                  TEXT NOT NULL,
        ended_at                    TEXT,
        status                      TEXT,
        stop_reason                 TEXT,
        error_type                  TEXT,
        detail                      TEXT,
        input_tokens                INTEGER NOT NULL DEFAULT 0,
        output_tokens               INTEGER NOT NULL DEFAULT 0,
        cache_creation_input_tokens INTEGER NOT NULL DEFAULT 0,
        cache_read_input_tokens     INTEGER NOT NULL DEFAULT 0
    );

    CREATE INDEX IF NOT EXISTS idx_turns_session_started_at ON turns(session_id, started_at);
";

fn turns_are_rows(transaction: &rusqlite::Transaction<'_>) -> rusqlite::Result<()> {
    transaction.execute_batch(TURNS_ARE_ROWS)?;
    if !table_has_column(transaction, "messages", "turn_id")? {
        transaction.execute_batch("ALTER TABLE messages ADD COLUMN turn_id TEXT")?;
    }
    Ok(())
}

/// The session a backgrounded spawn runs, on its task's row. Safe to replay: a column that exists
/// is left alone.
fn background_tasks_name_their_subagent(
    transaction: &rusqlite::Transaction<'_>,
) -> rusqlite::Result<()> {
    if !table_has_column(transaction, "background_tasks", "subagent_id")? {
        transaction.execute_batch("ALTER TABLE background_tasks ADD COLUMN subagent_id TEXT")?;
    }
    Ok(())
}

/// Both full-text indexes with `remove_diacritics 2`, which folds every diacritic where the
/// tokenizer's default folds only the common Latin ones: `viet` did not find `Việt`. A virtual
/// table's tokenizer cannot be altered, so each is dropped and created again. The memory index
/// reads its words from the `memories` table, so FTS5's own `rebuild` refills it here and the
/// open that follows finds it whole; the session index's words are Meka's reading of a row, which
/// a migration may not call for, so it is left empty for `crate::search::reconcile_index`
/// to fill, the pass that fills a fresh store's. Safe to replay: a second run drops, creates and
/// refills the same tables.
const SEARCH_INDEXES_FOLD_EVERY_DIACRITIC: &str = "
    DROP TABLE IF EXISTS memories_fts;
    CREATE VIRTUAL TABLE memories_fts USING fts5(
        name,
        description,
        tags,
        body,
        content = 'memories',
        content_rowid = 'id',
        tokenize = 'porter unicode61 remove_diacritics 2'
    );
    INSERT INTO memories_fts(memories_fts) VALUES('rebuild');
    DROP TABLE IF EXISTS messages_fts;
    CREATE VIRTUAL TABLE messages_fts USING fts5(
        text,
        content = '',
        contentless_delete = 1,
        tokenize = 'porter unicode61 remove_diacritics 2'
    );
";

/// The inbox table. `appended_at` is written by the transaction that writes the conversation row
/// the item rode; the partial unique index is what makes a client's retry find its earlier row.
const INBOX_ITEMS: &str = "
    CREATE TABLE IF NOT EXISTS inbox_items (
        id              TEXT PRIMARY KEY,
        session_id      TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
        class           TEXT NOT NULL,
        source          TEXT NOT NULL,
        body            TEXT NOT NULL,
        token_id        TEXT,
        idempotency_key TEXT,
        created_at      TEXT NOT NULL,
        not_before      TEXT,
        attempts        INTEGER NOT NULL DEFAULT 0,
        appended_at     TEXT,
        delivered_at    TEXT,
        withdrawn_at    TEXT,
        failure         TEXT
    );

    CREATE UNIQUE INDEX IF NOT EXISTS idx_inbox_items_session_token_idempotency_key
        ON inbox_items(session_id, token_id, idempotency_key)
        WHERE idempotency_key IS NOT NULL;

    CREATE INDEX IF NOT EXISTS idx_inbox_items_session_delivered_at
        ON inbox_items(session_id, delivered_at);
";

/// The index behind the two questions asked of a session's rows by kind: where its last
/// `compact_boundary` row is, and how many it has.
const MESSAGES_KIND_INDEX: &str = "
    CREATE INDEX IF NOT EXISTS idx_messages_session_id_kind ON messages(session_id, kind);
";

/// The step after which a store has no `provider_credentials` object, named once because
/// [`classify_by_shape`] classifies such a store at the version this entry leaves it.
const NAMES_FOLLOW_THE_VOCABULARY: &str = "names_follow_the_vocabulary";

/// The step after which a store's recall entries are in `recall_entries`, named once because
/// [`classify_by_shape`] classifies such a store at the version this entry leaves it.
const RECALL_ENTRIES_TAKE_THEIR_NAME: &str = "recall_entries_take_their_name";

/// The step after which a store's schedules are in `schedules`, named once because
/// [`classify_by_shape`] classifies such a store at the version this entry leaves it.
const SCHEDULES_TAKE_THEIR_NAME: &str = "schedules_take_their_name";

/// The columns a copy a compaction kept says where it was said in, `said_turn_id` and `said_at`,
/// the index the turn sweep finds the turns they name by, and every copy written before them, which
/// says what the row its chain of copies starts from says: that row's own turn and time, or where
/// it says it was said when it says so. A copy the sweep already left standing alone names no row
/// to read it from, and says nothing. Safe to replay: a column is added only where it is missing,
/// and a copy that says something is left as it is.
fn kept_copies_say_where_they_were_said(
    transaction: &rusqlite::Transaction<'_>,
) -> rusqlite::Result<()> {
    if !table_has_column(transaction, "messages", "said_turn_id")? {
        transaction.execute_batch("ALTER TABLE messages ADD COLUMN said_turn_id TEXT")?;
    }
    if !table_has_column(transaction, "messages", "said_at")? {
        transaction.execute_batch("ALTER TABLE messages ADD COLUMN said_at TEXT")?;
    }
    transaction.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_messages_said_turns ON messages(session_id) \
         WHERE said_turn_id IS NOT NULL",
    )?;
    // A link that does not point back down the log ends the chain, so a hand-edited one cannot
    // loop, and a row that says where it was said ends it too; the row a chain starts from is its
    // lowest. Joined once, where a lookup in each `SET` would read every chain again per copy.
    transaction.execute_batch(
        "WITH RECURSIVE chain(copy, at) AS (
             SELECT id, copy_of FROM messages
             WHERE copy_of IS NOT NULL AND copy_of < id AND said_at IS NULL
             UNION ALL
             SELECT chain.copy, m.copy_of FROM chain JOIN messages m ON m.id = chain.at
             WHERE m.copy_of IS NOT NULL AND m.copy_of < m.id AND m.said_at IS NULL
         ),
         roots(copy, root) AS (SELECT copy, MIN(at) FROM chain GROUP BY copy)
         UPDATE messages SET
             said_turn_id = CASE WHEN r.said_at IS NULL THEN r.turn_id ELSE r.said_turn_id END,
             said_at = COALESCE(r.said_at, r.created_at)
         FROM roots JOIN messages r ON r.id = roots.root
         WHERE roots.copy = messages.id",
    )
}

/// Every `type` an inbox item's recorded error names under `https://meka.run/errors/` moves to
/// `https://meka.bot/errors/`, its last segment kept. The object is compact JSON, and a quote
/// inside one of its strings is escaped, so the pair matches where it is a member and nowhere
/// else. Safe to replay: a moved `type` no longer matches.
fn inbox_errors_name_their_type_under_meka_bot(
    transaction: &rusqlite::Transaction<'_>,
) -> rusqlite::Result<()> {
    transaction.execute_batch(
        "UPDATE inbox_items SET last_error = replace(last_error, \
             '\"type\":\"https://meka.run/errors/', '\"type\":\"https://meka.bot/errors/') \
         WHERE instr(last_error, '\"type\":\"https://meka.run/errors/') > 0",
    )
}

fn background_starts_record_their_task(
    transaction: &rusqlite::Transaction<'_>,
) -> rusqlite::Result<()> {
    const KINDS: &str = "kind IN ('assistant', 'tool_results', 'repair')";
    let sessions: Vec<String> = transaction
        .prepare(&format!(
            "SELECT DISTINCT session_id FROM messages WHERE {KINDS}"
        ))?
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    for session_id in sessions {
        let rows: Vec<(i64, String)> = transaction
            .prepare(&format!(
                "SELECT id, content FROM messages WHERE session_id = ?1 AND {KINDS} ORDER BY id"
            ))?
            .query_map([&session_id], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        let tasks: Vec<StartedTask0_90> = transaction
            .prepare("SELECT id, subagent_id FROM background_tasks WHERE session_id = ?1")?
            .query_map([&session_id], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        // The one task of the session the short id names: its whole id and its sub-agent.
        let task_of = |short: &str| -> Option<StartedTask0_90> {
            let mut named = tasks.iter().filter(|(id, _)| id.starts_with(short));
            match (named.next(), named.next()) {
                (Some(task), None) => Some(task.clone()),
                _ => None,
            }
        };
        let mut backgrounded = std::collections::HashMap::new();
        for (id, content) in rows {
            let Ok(mut value) = serde_json::from_str::<serde_json::Value>(&content) else {
                continue;
            };
            if !record_background_starts_0_90(&mut value, &mut backgrounded, &task_of) {
                continue;
            }
            let encoded = match serde_json::to_string(&value) {
                Ok(encoded) => encoded,
                Err(error) => {
                    return Err(rusqlite::Error::ToSqlConversionFailure(Box::new(error)));
                }
            };
            transaction.execute(
                "UPDATE messages SET content = ?1 WHERE id = ?2",
                rusqlite::params![encoded, id],
            )?;
        }
    }
    Ok(())
}

/// The task a started answer's short id names: its whole id and the sub-agent it links.
type StartedTask0_90 = (String, Option<String>);

/// How the answer to a call that went to the background began before 0.91 recorded the task with
/// the result. Frozen here, since the answer may change and this converts what was written then.
const STARTED_ANSWER_0_90: &str = "Started in the background as task ";

/// Record on every result that answered a backgrounded call before 0.91 the task its words name,
/// as the result's `display.background`: by the whole id and with the sub-agent `task_of` finds
/// for the short one, else by the short id alone.
/// Walks `value` in document order and keeps `backgrounded`, each call's id and whether it asked
/// for the background, across the walks of one session, so a result pairs with the latest call
/// under its id: providers reuse ids round to round. A call's `input` is the model's data and is
/// not descended into. A result that records a start already is left as it is. Reports whether
/// anything changed; one walk serves the store and an archive.
fn record_background_starts_0_90(
    value: &mut serde_json::Value,
    backgrounded: &mut std::collections::HashMap<String, bool>,
    task_of: &dyn Fn(&str) -> Option<StartedTask0_90>,
) -> bool {
    match value {
        serde_json::Value::Object(object) => {
            match object.get("type").and_then(|kind| kind.as_str()) {
                Some("tool_use") => {
                    if let Some(id) = object.get("id").and_then(|id| id.as_str()) {
                        let asked = object
                            .get("input")
                            .and_then(|input| input.get("background"))
                            .and_then(serde_json::Value::as_bool)
                            == Some(true);
                        backgrounded.insert(id.to_string(), asked);
                    }
                    false
                }
                Some("tool_result") => {
                    let asked = object
                        .get("tool_use_id")
                        .and_then(|id| id.as_str())
                        .and_then(|id| backgrounded.get(id))
                        .copied()
                        == Some(true);
                    let recorded = object
                        .get("display")
                        .and_then(|display| display.get("background"))
                        .is_some();
                    let task = object
                        .get("content")
                        .and_then(|content| content.get(0))
                        .filter(|item| {
                            item.get("type").and_then(|kind| kind.as_str()) == Some("text")
                        })
                        .and_then(|item| item.get("text"))
                        .and_then(|text| text.as_str())
                        .and_then(|text| text.strip_prefix(STARTED_ANSWER_0_90))
                        .and_then(|rest| rest.split_once(" ("))
                        .map(|(task, _)| task.to_string())
                        .filter(|task| !task.is_empty());
                    let (true, false, Some(task)) = (asked, recorded, task) else {
                        return false;
                    };
                    let start = match task_of(&task) {
                        Some((id, Some(subagent))) => {
                            serde_json::json!({ "task": id, "subagent": subagent })
                        }
                        Some((id, None)) => serde_json::json!({ "task": id }),
                        None => serde_json::json!({ "task": task }),
                    };
                    let display = object
                        .entry("display")
                        .or_insert_with(|| serde_json::json!({}));
                    if !display.is_object() {
                        *display = serde_json::json!({});
                    }
                    if let Some(display) = display.as_object_mut() {
                        display.insert("background".to_string(), start);
                    }
                    true
                }
                _ => {
                    let mut changed = false;
                    for child in object.values_mut() {
                        changed |= record_background_starts_0_90(child, backgrounded, task_of);
                    }
                    changed
                }
            }
        }
        serde_json::Value::Array(items) => {
            let mut changed = false;
            for item in items {
                changed |= record_background_starts_0_90(item, backgrounded, task_of);
            }
            changed
        }
        _ => false,
    }
}

/// Each result that answered a backgrounded call in an archive from before 0.91 records the task
/// its words name. An archive carries no task rows, so none names a sub-agent.
fn record_background_starts_in_archive_0_90(document: &mut serde_json::Value) {
    let Some(sessions) = document
        .get_mut("sessions")
        .and_then(|sessions| sessions.as_array_mut())
    else {
        return;
    };
    for session in sessions {
        if let Some(events) = session.get_mut("events") {
            record_background_starts_0_90(events, &mut std::collections::HashMap::new(), &|_| None);
        }
    }
}

/// What Meka wrote into a conversation as text before 0.92 typed it, read here once by the exact
/// words each release wrote: the notes it put in place of what it removed, the summary a
/// compaction writes, a call whose arguments did not parse, the caption ahead of an image and the
/// reference a large output was saved behind. A person's words that happen to look alike are left
/// as they are by every rule here: a note needs one of the labels and one of the openings below, a
/// caption needs the image it names after it, a summary needs the heading opening a message's
/// first block, and a glued note a message of one text block, which only a row from before every
/// turn carried its context block is.
fn meka_s_own_content_is_typed(transaction: &rusqlite::Transaction<'_>) -> rusqlite::Result<()> {
    const KINDS: &str = "kind IN ('user', 'user_blocks', 'tool_results', 'assistant', 'repair', 'compact_boundary')";
    let sessions: Vec<String> = transaction
        .prepare(&format!(
            "SELECT DISTINCT session_id FROM messages WHERE {KINDS}"
        ))?
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    for session_id in sessions {
        let rows: Vec<(i64, String, String)> = transaction
            .prepare(&format!(
                "SELECT id, kind, content FROM messages WHERE session_id = ?1 AND {KINDS} ORDER BY id"
            ))?
            .query_map([&session_id], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
            .collect::<rusqlite::Result<_>>()?;
        for (id, kind, content) in rows {
            let Some((kind, content)) = type_row_content_0_91(&kind, &content)? else {
                continue;
            };
            transaction.execute(
                "UPDATE messages SET kind = ?1, content = ?2 WHERE id = ?3",
                rusqlite::params![kind, content, id],
            )?;
        }
    }
    Ok(())
}

/// The labels Meka put ahead of its notes before 0.92 typed them: `[meka harness] ` from 0.44,
/// `[meka] ` before.
const NOTE_LABELS_0_91: [&str; 2] = ["[meka harness] ", "[meka] "];

/// How every note Meka wrote opens, in every wording a release wrote: from 0.46 a provider
/// "rejected", before it "refused".
const NOTE_OPENINGS_0_91: [&str; 9] = [
    "An image attached to this message was removed because the provider rejected it: ",
    "An image attached to this message was removed because the provider refused it: ",
    "An image here was removed: it is declared ",
    "The provider rejected this tool result, so its non-text content was removed",
    "The provider refused this tool result, so its non-text content was removed",
    "The provider rejected the request carrying this call, so its arguments and result were \
     removed",
    "The provider refused the request carrying this call, so its arguments and result were removed",
    "Sent but not declared in this tool's schema",
    "Called without loading its schema",
];

/// How the note on a call made without its tool's schema opens, the one note Meka appended to a
/// tool's own output rather than writing as an item of its own.
const SCHEMA_NOTE_OPENINGS_0_91: [&str; 2] = [
    "Sent but not declared in this tool's schema",
    "Called without loading its schema",
];

/// The text that stood where the request budget took an image out before 0.92.
const IMAGE_PLACEHOLDER_0_91: &str = "[image redacted to fit request size budget]";

/// The note that stands there from 0.92: what the replay computes for the same image, so a copy a
/// compaction kept of a redacted view still equals the view an archive's import recomputes.
const BUDGET_NOTE_0_92: &str = "An image here was removed to fit the request size budget.";

/// How the message a compaction writes opens, the heading and the blank line under it.
const SUMMARY_OPENING_0_91: &str = "[Conversation summary from session compaction]\n\n";

/// The keys a call whose arguments did not parse held its reason under: `_agsh_invalid_arguments`
/// before the project took Meka's name, `_meka_invalid_arguments` after.
const UNPARSED_ARGUMENT_KEYS_0_91: [&str; 2] =
    ["_meka_invalid_arguments", "_agsh_invalid_arguments"];

/// The keys a call a refused request emptied held its breadcrumb under, one per label.
const EMPTIED_ARGUMENT_KEYS_0_91: [&str; 2] = ["[meka harness]", "[meka]"];

/// How the caption a tool wrote ahead of an image opens: `file_read`'s, `web_fetch`'s and
/// `image_render`'s.
const CAPTION_OPENINGS_0_91: [&str; 3] =
    ["[Image: ", "[Image fetched from ", "[Image rendered from "];

/// A row's kind and content with what Meka wrote as text typed, or `None` when there was nothing to
/// type. A `user` row held a message of text alone, flattened; one a note or a summary is found in
/// becomes `user_blocks`, the kind a message of other blocks is stored under.
fn type_row_content_0_91(kind: &str, content: &str) -> rusqlite::Result<Option<(String, String)>> {
    let encode = |value: &serde_json::Value| {
        serde_json::to_string(value)
            .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))
    };
    if kind == "user" {
        let mut blocks = vec![serde_json::json!({"type": "text", "text": content})];
        if !type_user_blocks_0_91(&mut blocks) {
            return Ok(None);
        }
        return Ok(Some((
            "user_blocks".to_string(),
            encode(&serde_json::Value::Array(blocks))?,
        )));
    }
    let Ok(mut value) = serde_json::from_str::<serde_json::Value>(content) else {
        return Ok(None);
    };
    let changed = match (kind, value.as_array_mut()) {
        ("user_blocks" | "tool_results", Some(blocks)) => type_user_blocks_0_91(blocks),
        ("assistant", Some(blocks)) => type_assistant_blocks_0_91(blocks),
        _ => type_content_0_91(&mut value),
    };
    Ok(if changed {
        Some((kind.to_string(), encode(&value)?))
    } else {
        None
    })
}

/// Type every message `value` holds, wherever it sits: a repair's messages, a boundary's summary
/// and the checkpoint rounds its record keeps, an archive's events. A message's blocks are not
/// descended into, since a call's arguments are the model's data. Reports whether anything
/// changed.
fn type_content_0_91(value: &mut serde_json::Value) -> bool {
    match value {
        serde_json::Value::Object(object) => {
            let mut changed = false;
            // A boundary: its summary is a message of one text block under the heading.
            if object.contains_key("replaced_count")
                && let Some(summary) = object
                    .get_mut("summary")
                    .and_then(|summary| summary.get_mut("content"))
                    .and_then(serde_json::Value::as_array_mut)
                && let [block] = summary.as_mut_slice()
                && let Some(text) = text_of_0_91(block)
                && text.starts_with(SUMMARY_OPENING_0_91)
            {
                *block = serde_json::json!({"type": "summary", "text": text});
                changed = true;
            }
            let role = object
                .get("role")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string);
            if let Some(role) = role
                && let Some(blocks) = object
                    .get_mut("content")
                    .and_then(serde_json::Value::as_array_mut)
            {
                return changed
                    | match role.as_str() {
                        "user" => type_user_blocks_0_91(blocks),
                        "assistant" => type_assistant_blocks_0_91(blocks),
                        _ => false,
                    };
            }
            for child in object.values_mut() {
                changed |= type_content_0_91(child);
            }
            changed
        }
        serde_json::Value::Array(items) => {
            let mut changed = false;
            for item in items {
                changed |= type_content_0_91(item);
            }
            changed
        }
        _ => false,
    }
}

/// The text of a `text` block or item, or `None` for any other.
fn text_of_0_91(block: &serde_json::Value) -> Option<String> {
    (block.get("type").and_then(serde_json::Value::as_str) == Some("text"))
        .then(|| block.get("text").and_then(serde_json::Value::as_str))
        .flatten()
        .map(str::to_string)
}

/// The note `text` is, as the sentence alone, when it is one of Meka's: a label and an opening,
/// or the redaction placeholder, which becomes today's note.
fn note_of_0_91(text: &str) -> Option<String> {
    if text == IMAGE_PLACEHOLDER_0_91 {
        return Some(BUDGET_NOTE_0_92.to_string());
    }
    NOTE_LABELS_0_91.iter().find_map(|label| {
        text.strip_prefix(label)
            .filter(|rest| {
                NOTE_OPENINGS_0_91
                    .iter()
                    .any(|opening| rest.starts_with(opening))
            })
            .map(str::to_string)
    })
}

/// A user message's blocks with its notes and its tool results' items typed. A message of one
/// text block is a row flattened before every turn carried its context block: a summary when it
/// opens under the heading, else the person's words with any note glued on after them. A first
/// block under the heading among others is a summary an interrupt joined its arrivals onto.
fn type_user_blocks_0_91(blocks: &mut Vec<serde_json::Value>) -> bool {
    if let [block] = blocks.as_mut_slice()
        && let Some(text) = text_of_0_91(block)
    {
        if text.starts_with(SUMMARY_OPENING_0_91) {
            *block = serde_json::json!({"type": "summary", "text": text});
            return true;
        }
        if let Some(split) = split_glued_notes_0_91(&text) {
            *blocks = split;
            return true;
        }
        return false;
    }
    let mut changed = false;
    if let Some(first) = blocks.first_mut()
        && let Some(text) = text_of_0_91(first)
        && text.starts_with(SUMMARY_OPENING_0_91)
    {
        *first = serde_json::json!({"type": "summary", "text": text});
        changed = true;
    }
    for block in blocks.iter_mut() {
        match block.get("type").and_then(serde_json::Value::as_str) {
            Some("text") => {
                if let Some(note) = text_of_0_91(block).and_then(|text| note_of_0_91(&text)) {
                    *block = serde_json::json!({"type": "harness_note", "note": note});
                    changed = true;
                }
            }
            Some("tool_result") => {
                if let Some(items) = block
                    .get_mut("content")
                    .and_then(serde_json::Value::as_array_mut)
                {
                    changed |= type_result_items_0_91(items);
                }
            }
            _ => {}
        }
    }
    changed
}

/// `text` as the blocks it was flattened from, when a note is glued into it: the words ahead, then
/// each note. `None` when it holds none.
fn split_glued_notes_0_91(text: &str) -> Option<Vec<serde_json::Value>> {
    let note_at = |from: usize| {
        (from..text.len())
            .filter(|at| text.is_char_boundary(*at))
            .find(|at| note_of_0_91(&text[*at..]).is_some())
    };
    let first = note_at(0)?;
    let mut blocks = Vec::new();
    if !text[..first].trim().is_empty() {
        blocks.push(serde_json::json!({"type": "text", "text": &text[..first]}));
    }
    let mut start = first;
    loop {
        let next = note_at(start + 1);
        let end = next.unwrap_or(text.len());
        if let Some(note) = note_of_0_91(&text[start..end]) {
            blocks.push(serde_json::json!({"type": "harness_note", "note": note}));
        }
        match next {
            Some(next) => start = next,
            None => break,
        }
    }
    Some(blocks)
}

/// A tool result's items with Meka's typed: a note, a caption ahead of the image it names, a large
/// output's reference, and the schema note appended to a tool's own text. A result that holds a
/// typed note was typed already, and the tool's text left in it may quote a note of its own.
fn type_result_items_0_91(items: &mut Vec<serde_json::Value>) -> bool {
    if items
        .iter()
        .any(|item| item.get("type").and_then(serde_json::Value::as_str) == Some("harness_note"))
    {
        return false;
    }
    let mut changed = false;
    let mut typed = Vec::with_capacity(items.len() + 1);
    for (index, item) in items.iter().enumerate() {
        let Some(text) = text_of_0_91(item) else {
            typed.push(item.clone());
            continue;
        };
        if let Some(note) = note_of_0_91(&text) {
            typed.push(serde_json::json!({"type": "harness_note", "note": note}));
        } else if let Some(large_output) = large_output_of_0_91(&text) {
            typed.push(large_output);
        } else if let Some(caption) = caption_of_0_91(&text)
            && items.get(index + 1).is_some_and(stands_for_an_image_0_91)
        {
            typed.push(serde_json::json!({"type": "image_caption", "caption": caption}));
        } else if let Some((output, note)) = split_schema_note_0_91(&text) {
            typed.push(serde_json::json!({"type": "text", "text": output}));
            typed.push(serde_json::json!({"type": "harness_note", "note": note}));
        } else {
            typed.push(item.clone());
            continue;
        }
        changed = true;
    }
    if changed {
        *items = typed;
    }
    changed
}

/// Whether `item` is an image, or what stood where one was: the redaction placeholder, or the note
/// on an image whose bytes disagreed with their type.
fn stands_for_an_image_0_91(item: &serde_json::Value) -> bool {
    item.get("type").and_then(serde_json::Value::as_str) == Some("image")
        || text_of_0_91(item).is_some_and(|text| {
            text == IMAGE_PLACEHOLDER_0_91
                || note_of_0_91(&text).is_some_and(|note| {
                    note.starts_with("An image here was removed: it is declared ")
                })
        })
}

/// The caption `text` is, without its brackets, when it is one a tool wrote ahead of an image.
fn caption_of_0_91(text: &str) -> Option<String> {
    (CAPTION_OPENINGS_0_91
        .iter()
        .any(|opening| text.starts_with(opening))
        && text.ends_with(']')
        && !text.contains('\n'))
    .then(|| text[1..text.len() - 1].to_string())
}

/// `text` split where the schema note was appended to it, the tool's own text and the note's
/// sentence, when one was: the last blank line followed by a label and the note's opening.
fn split_schema_note_0_91(text: &str) -> Option<(String, String)> {
    NOTE_LABELS_0_91.iter().find_map(|label| {
        let at = text.rfind(&format!("\n\n{label}"))?;
        let note = &text[at + 2 + label.len()..];
        SCHEMA_NOTE_OPENINGS_0_91
            .iter()
            .any(|opening| note.starts_with(opening))
            .then(|| (text[..at].to_string(), note.to_string()))
    })
}

/// The large output `text` refers to, as the item that types it, when it is the reference a spill
/// left: the entry, the size, and the opening it quotes, read by the count its header states. The
/// header said characters before 0.30, and the writer counted bytes all along.
fn large_output_of_0_91(text: &str) -> Option<serde_json::Value> {
    let rest = text.strip_prefix("<large-output name=\"")?;
    let (entry, rest) = rest.split_once("\" size=\"")?;
    let (size, rest) = rest.split_once("\">\n")?;
    let size: usize = size.parse().ok()?;
    let (_, rest) = rest.split_once("\n\nPreview (first ")?;
    let (count, rest) = rest.split_once(' ')?;
    let count: usize = count.parse().ok()?;
    let rest = rest
        .strip_prefix("bytes):\n")
        .or_else(|| rest.strip_prefix("characters):\n"))?;
    let (preview, rest) = (rest.get(..count)?, rest.get(count..)?);
    if rest != "\n</large-output>" && rest != "\n...\n</large-output>" {
        return None;
    }
    Some(serde_json::json!({
        "type": "large_output",
        "scratchpad_entry": entry,
        "size_bytes": size,
        "preview": preview,
    }))
}

/// An assistant message's calls with their arguments typed: the reason a call that did not parse
/// held under a key becomes its `unparsed` error, the text it was sent with never kept; a call a
/// refused request emptied goes back to `{}`.
fn type_assistant_blocks_0_91(blocks: &mut [serde_json::Value]) -> bool {
    let mut changed = false;
    for block in blocks.iter_mut() {
        if block.get("type").and_then(serde_json::Value::as_str) != Some("tool_use") {
            continue;
        }
        let Some((key, value)) = block
            .get("input")
            .and_then(serde_json::Value::as_object)
            .filter(|input| input.len() == 1)
            .and_then(|input| input.iter().next())
            .map(|(key, value)| (key.clone(), value.clone()))
        else {
            continue;
        };
        if UNPARSED_ARGUMENT_KEYS_0_91.contains(&key.as_str())
            && let Some(reason) = value.as_str()
        {
            block["input"] = serde_json::json!({});
            block["unparsed"] = serde_json::json!({"error": reason});
            changed = true;
        } else if EMPTIED_ARGUMENT_KEYS_0_91.contains(&key.as_str())
            && value
                .as_str()
                .is_some_and(|breadcrumb| breadcrumb.starts_with("arguments removed"))
        {
            block["input"] = serde_json::json!({});
            changed = true;
        }
    }
    changed
}

/// What [`meka_s_own_content_is_typed`] types, in every session of an archive from before 0.92.
fn type_content_in_archive_0_91(document: &mut serde_json::Value) {
    let Some(sessions) = document
        .get_mut("sessions")
        .and_then(|sessions| sessions.as_array_mut())
    else {
        return;
    };
    for session in sessions {
        if let Some(events) = session.get_mut("events") {
            type_content_0_91(events);
        }
    }
}

/// What [`replies_are_recorded_as_returned`] records, in every session of an archive from before
/// 0.92 recorded replies as returned: each reply's blocks, the stop its sentence named, a turn's
/// last reply's stop from the turn's own record where that says something, and a kept copy's
/// record from the row it copies.
fn record_replies_in_archive_0_91(document: &mut serde_json::Value) {
    let Some(sessions) = document
        .get_mut("sessions")
        .and_then(|sessions| sessions.as_array_mut())
    else {
        return;
    };
    for session in sessions {
        let endings: Vec<(String, String)> = session
            .get("turns")
            .and_then(serde_json::Value::as_array)
            .into_iter()
            .flatten()
            .filter(|turn| {
                turn.get("status").and_then(serde_json::Value::as_str) == Some("succeeded")
                    && matches!(
                        turn.get("stop_reason").and_then(serde_json::Value::as_str),
                        Some("max_tokens" | "refusal")
                    )
            })
            .filter_map(|turn| {
                Some((
                    turn.get("id")?.as_str()?.to_string(),
                    turn.get("stop_reason")?.as_str()?.to_string(),
                ))
            })
            .collect();
        let Some(events) = session
            .get_mut("events")
            .and_then(serde_json::Value::as_array_mut)
        else {
            continue;
        };
        for event in events.iter_mut() {
            let mut stops = Vec::new();
            let is_reply = event
                .get("event")
                .and_then(|inner| inner.get("Append"))
                .and_then(|message| message.get("role"))
                .and_then(serde_json::Value::as_str)
                == Some("assistant");
            if let Some(inner) = event.get_mut("event") {
                record_replies_as_returned_0_91(inner, &mut stops);
            }
            if is_reply
                && event.get("reply").is_none_or(serde_json::Value::is_null)
                && let Some(Some(stop)) = stops.first()
                && let Some(object) = event.as_object_mut()
            {
                object.insert("reply".to_string(), serde_json::json!({ "stop": stop }));
            }
        }
        for (turn_id, stop_reason) in endings {
            let last = events.iter_mut().rev().find(|event| {
                event.get("turn_id").and_then(serde_json::Value::as_str) == Some(turn_id.as_str())
                    && event.get("copy_of").is_none_or(serde_json::Value::is_null)
                    && event.get("said_at").is_none_or(serde_json::Value::is_null)
                    && event
                        .get("event")
                        .and_then(|inner| inner.get("Append"))
                        .and_then(|message| message.get("role"))
                        .and_then(serde_json::Value::as_str)
                        == Some("assistant")
            });
            if let Some(event) = last
                && event.get("reply").is_none_or(serde_json::Value::is_null)
                && let Some(object) = event.as_object_mut()
            {
                object.insert(
                    "reply".to_string(),
                    serde_json::json!({"stop": {"reason": stop_reason}}),
                );
            }
        }
        // A copy a compaction kept stands for its row, and is the record once the row is swept.
        for index in 0..events.len() {
            let unrecorded = events
                .get(index)
                .is_some_and(|event| event.get("reply").is_none_or(serde_json::Value::is_null));
            let Some(record) = events
                .get(index)
                .and_then(|event| event.get("copy_of"))
                .and_then(serde_json::Value::as_u64)
                .and_then(|original| usize::try_from(original).ok())
                .filter(|_| unrecorded)
                .and_then(|original| events.get(original))
                .and_then(|original| original.get("reply"))
                .filter(|record| !record.is_null())
                .cloned()
            else {
                continue;
            };
            if let Some(object) = events
                .get_mut(index)
                .and_then(serde_json::Value::as_object_mut)
            {
                object.insert("reply".to_string(), record);
            }
        }
    }
}

fn recall_entries_take_their_name(transaction: &rusqlite::Transaction<'_>) -> rusqlite::Result<()> {
    let tables: Vec<String> = transaction
        .prepare(
            "SELECT name FROM sqlite_master WHERE type = 'table' \
             AND name IN ('prompt_history', 'recall_entries')",
        )?
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    if tables.iter().any(|name| name == "prompt_history")
        && !tables.iter().any(|name| name == "recall_entries")
    {
        transaction.execute_batch("ALTER TABLE prompt_history RENAME TO recall_entries")?;
    }
    Ok(())
}

const PROMPT_HISTORY_0_46: &str = "CREATE TABLE IF NOT EXISTS prompt_history (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    command_line TEXT NOT NULL,
    created_at TEXT NOT NULL
)";

const BACKGROUND_TASKS_CANCELED: &str =
    "UPDATE background_tasks SET status = 'canceled' WHERE status = 'cancelled'";

/// A session records the context occupancy the provider last reported.
fn sessions_record_their_context_tokens(
    transaction: &rusqlite::Transaction<'_>,
) -> rusqlite::Result<()> {
    let columns = {
        let mut statement = transaction.prepare("SELECT name FROM pragma_table_info(?1)")?;
        let rows = statement.query_map(["sessions"], |row| row.get::<_, String>(0))?;
        rows.collect::<rusqlite::Result<Vec<String>>>()?
    };
    // Guarded for the reason the module docs give: a store that lost its `user_version` replays
    // every step after the baseline, and a bare `ADD COLUMN` would then refuse it forever.
    if !columns.iter().any(|column| column == "context_tokens") {
        transaction.execute_batch("ALTER TABLE sessions ADD COLUMN context_tokens INTEGER")?;
    }
    Ok(())
}

fn turns_record_why_they_were_canceled(
    transaction: &rusqlite::Transaction<'_>,
) -> rusqlite::Result<()> {
    let columns = {
        let mut statement = transaction.prepare("SELECT name FROM pragma_table_info(?1)")?;
        let rows = statement.query_map(["turns"], |row| row.get::<_, String>(0))?;
        rows.collect::<rusqlite::Result<Vec<String>>>()?
    };
    // Guarded for the reason the module docs give: a store that lost its `user_version` replays
    // every step after the baseline, and a bare `ADD COLUMN` would then refuse it forever.
    if !columns.iter().any(|column| column == "cancel_reason") {
        transaction.execute_batch("ALTER TABLE turns ADD COLUMN cancel_reason TEXT")?;
    }
    Ok(())
}

/// `turns.profile`, nullable: the fallback that served the turn, absent when the session's own
/// profile did. Guarded on the column set for the reason the module docs give.
fn turns_record_the_profile_that_served_them(
    transaction: &rusqlite::Transaction<'_>,
) -> rusqlite::Result<()> {
    if !table_has_column(transaction, "turns", "profile")? {
        transaction.execute_batch("ALTER TABLE turns ADD COLUMN profile TEXT")?;
    }
    Ok(())
}

/// `inbox_items.last_error`, nullable: why the last turn opened on a pending item failed, cleared
/// with the row's other waiting state. Guarded on the column set for the reason the module docs
/// give.
fn inbox_items_remember_why_their_last_turn_failed(
    transaction: &rusqlite::Transaction<'_>,
) -> rusqlite::Result<()> {
    if !table_has_column(transaction, "inbox_items", "last_error")? {
        transaction.execute_batch("ALTER TABLE inbox_items ADD COLUMN last_error TEXT")?;
    }
    Ok(())
}

/// `last_error` holds the API's error object as JSON; a value that is not one is cleared. Safe
/// twice: an object is left alone and a cleared column stays cleared.
fn inbox_items_record_errors_as_objects(
    transaction: &rusqlite::Transaction<'_>,
) -> rusqlite::Result<()> {
    transaction.execute_batch(
        "UPDATE inbox_items SET last_error = NULL \
         WHERE last_error IS NOT NULL AND substr(last_error, 1, 1) <> '{'",
    )?;
    Ok(())
}

/// Every object takes the name the vocabulary gives it, and two leftovers go.
///
/// `tool_outputs` becomes `scratchpad_entries`, the table of what every string and identifier
/// already calls a scratchpad entry. `messages.role` becomes `kind`: four of its seven values
/// (`user_blocks`, `tool_results`, `compact_boundary`, `repair`, `redact`) were never roles, and
/// `kind` is what every other discriminator in the store is called. A column that names another
/// object is named for the object, as `profile` and `account` already are: `background_tasks.tool`
/// and `scratchpad_entry`, `mcp_credentials.server`. `blobs.size` becomes `size_bytes`, beside a
/// column that is literally the bytes. The eight `stat_` counters on `sessions` lose a prefix
/// nothing above the store ever used. The two indexes not named `idx_<table>_<columns>` are.
///
/// `memories.last_read_at` goes: written on every read and read by nothing. The
/// `provider_credentials` view goes: [`credentials_belong_to_accounts`] kept it so the frozen
/// [`sessions_name_their_provider`] could replay over a store that lost its `user_version`, and
/// [`classify_by_shape`] now classifies a store without the view past that step instead, so no
/// replay reaches the query.
///
/// Every rename is guarded on the name it converts from, so a replay finds nothing to do, and the
/// index changes are `IF EXISTS` and `IF NOT EXISTS`. [`rename_column`] is not used: its
/// both-present arm drops the old column, which is right for the two columns a frozen step puts
/// back empty and wrong for every column here, where the old one would be the one with the data.
fn names_follow_the_vocabulary(transaction: &rusqlite::Transaction<'_>) -> rusqlite::Result<()> {
    let object_type = |name: &str| -> rusqlite::Result<Option<String>> {
        let mut statement =
            transaction.prepare("SELECT type FROM sqlite_master WHERE name = ?1 LIMIT 1")?;
        let mut rows = statement.query([name])?;
        match rows.next()? {
            Some(row) => Ok(Some(row.get::<_, String>(0)?)),
            None => Ok(None),
        }
    };
    if object_type("provider_credentials")?.as_deref() == Some("view") {
        transaction.execute_batch("DROP VIEW provider_credentials")?;
    }
    if object_type("tool_outputs")?.as_deref() == Some("table")
        && object_type("scratchpad_entries")?.is_none()
    {
        transaction.execute_batch("ALTER TABLE tool_outputs RENAME TO scratchpad_entries")?;
    }
    for (table, from, to) in [
        ("messages", "role", "kind"),
        ("background_tasks", "tool_name", "tool"),
        ("background_tasks", "scratchpad_name", "scratchpad_entry"),
        ("mcp_credentials", "server_name", "server"),
        ("blobs", "size", "size_bytes"),
        ("sessions", "stat_turns", "turns"),
        ("sessions", "stat_input_tokens", "input_tokens"),
        ("sessions", "stat_output_tokens", "output_tokens"),
        (
            "sessions",
            "stat_cache_creation_input_tokens",
            "cache_creation_input_tokens",
        ),
        (
            "sessions",
            "stat_cache_read_input_tokens",
            "cache_read_input_tokens",
        ),
        ("sessions", "stat_redactions", "redactions"),
        ("sessions", "stat_redacted_images", "redacted_images"),
        ("sessions", "stat_redacted_bytes", "redacted_bytes"),
    ] {
        rename_column_once(transaction, table, from, to)?;
    }
    if table_has_column(transaction, "memories", "last_read_at")? {
        transaction.execute_batch("ALTER TABLE memories DROP COLUMN last_read_at")?;
    }
    transaction.execute_batch(
        "DROP INDEX IF EXISTS idx_background_tasks_session_status;
         CREATE INDEX IF NOT EXISTS idx_background_tasks_session_id_status
             ON background_tasks(session_id, status);
         DROP INDEX IF EXISTS idx_memories_rank;
         CREATE INDEX IF NOT EXISTS idx_memories_priority_created_at
             ON memories(priority, created_at DESC);",
    )?;
    Ok(())
}

/// `ALTER TABLE … RENAME COLUMN`, only while the table has `from` and not `to`.
///
/// A table that has both is left as it is. [`rename_column`] drops `from` in that case because a
/// frozen step puts its two columns back empty on a replay; no column this serves has such a
/// step, so both present means a hand-edited store, and the old column is the one holding the
/// data. Leaving it changes nothing, and the fingerprint check names the shape on the next open.
fn rename_column_once(
    transaction: &rusqlite::Transaction<'_>,
    table: &str,
    from: &str,
    to: &str,
) -> rusqlite::Result<()> {
    if table_has_column(transaction, table, from)? && !table_has_column(transaction, table, to)? {
        transaction.execute_batch(&format!("ALTER TABLE {table} RENAME COLUMN {from} TO {to}"))?;
    }
    Ok(())
}

fn table_has_column(
    transaction: &rusqlite::Transaction<'_>,
    table: &str,
    column: &str,
) -> rusqlite::Result<bool> {
    let count: i64 = transaction.query_row(
        "SELECT count(*) FROM pragma_table_info(?1) WHERE name = ?2",
        [table, column],
        |row| row.get(0),
    )?;
    Ok(count > 0)
}

/// What [`plan`] decided, and what [`apply`] will do about it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Plan {
    /// The version the store is at, after classifying an unversioned one.
    pub(crate) from: u32,
    /// The version it will be at once [`apply`] returns.
    pub(crate) head: u32,
    /// Whether `from` was read off the store's shape rather than its `user_version`. Such a store
    /// is stamped even when no step runs, so it is classified once and believed afterwards.
    pub(crate) classified: bool,
}

impl Plan {
    /// Whether anything would be written: a step, or the version a classified store never had.
    /// The overwhelmingly common answer is `false`, and the caller uses it to skip the
    /// transaction rather than paying for a no-op write on every process start.
    pub(crate) fn has_work(&self) -> bool {
        self.migrates() || self.classified
    }

    /// Whether a step runs, which is when the store is worth copying first.
    pub(crate) fn migrates(&self) -> bool {
        self.from < self.head
    }
}

/// Decide what this store needs, writing nothing.
///
/// Must be called with the schema lock held, and its answer used under the same lock: two processes
/// starting together would otherwise both read "needs migrating" and both try.
pub(crate) fn plan(connection: &rusqlite::Connection) -> Result<Plan> {
    let head = MIGRATIONS.len() as u32;
    let stored = user_version(connection)?;
    // A store from a newer Meka. Refused rather than migrated, because the steps that would bring
    // it here do not exist in this binary and running the ones that do would be inventing a
    // downgrade.
    if stored > head {
        return Err(MekaError::Database(format!(
            "{} is at schema version {} and this Meka only knows {}, so it was written by a newer \
             release. Nothing has been changed. Upgrade Meka",
            store_name(connection),
            stored,
            head
        )));
    }
    let classified = stored <= RETIRED_INITIALIZED_FLAG;
    let from = if classified {
        classify_by_shape(connection)?
    } else {
        stored
    };
    // A store that says it is current has to look current. The one way to be stamped at head with
    // some other shape is to have been copied without the `-wal` that held the last migration's
    // writes, or restored from a dump that dropped `user_version` and then re-stamped; either way
    // the tables are not what this version number means, and every later statement would fail
    // somewhere unhelpful.
    if from == head {
        let fingerprint = schema_fingerprint(connection).map_err(|error| {
            MekaError::Database(format!(
                "failed to read the schema of {}: {}",
                store_name(connection),
                error
            ))
        })?;
        if fingerprint != HEAD_SCHEMA_FINGERPRINT {
            return Err(MekaError::Database(format!(
                "{} is stamped at schema version {} but its tables do not have that version's \
                 shape. If it was copied from another machine or directory, copy its `-wal` and \
                 `-shm` companions with it. Nothing has been changed",
                store_name(connection),
                head
            )));
        }
    }
    Ok(Plan {
        from,
        head,
        classified,
    })
}

/// Every table the ledger owns at head, which is what the fingerprint describes. Only these: a
/// digest of everything in `sqlite_master` refused a store the moment another tool added a table
/// beside Meka's (a replication tool's sequence table, a hand-made one), and the refusal
/// prescribed a `-wal` remedy that could not apply. A table missing from this list digests as
/// empty, so a store that lost one is still refused. The two FTS indexes and their shadow tables
/// are left out: `store::memory::reconcile_index` and `store::search::reconcile_index` bring each
/// to this build's definition after this check, so their shape is not the ledger's to pin.
const HEAD_TABLES: &[&str] = &[
    "account_credentials",
    "background_tasks",
    "blobs",
    "inbox_items",
    "mcp_credential_generations",
    "mcp_credentials",
    "memories",
    "message_blobs",
    "messages",
    "projects",
    "recall_entries",
    "schedules",
    "scratchpad_entries",
    "sessions",
    "turns",
];

/// The shape of the schema at head, as [`schema_fingerprint`] computes it. Pinned by
/// `the_head_schema_fingerprint_is_pinned`, so a new migration updates this alongside the ledger.
const HEAD_SCHEMA_FINGERPRINT: u64 = 7_471_482_584_958_421_530;

/// A digest of every table's columns, independent of how the table came to have them.
///
/// Built from `PRAGMA table_info` rather than the `CREATE TABLE` text in `sqlite_master`, because
/// a column added by `ALTER TABLE` and one written inline produce different text for the same
/// schema, and a store that migrated here and one created at head must agree. The columns are
/// digested sorted by name and without their position, for the same reason one level down: an
/// `ALTER TABLE ... ADD COLUMN` appends, so a migrated store carries the same columns as a fresh
/// baseline in a different order, and a digest that included the order refused every store that
/// had ever been migrated. Only the tables in [`HEAD_TABLES`] are described; see there for why.
pub(crate) fn schema_fingerprint(connection: &rusqlite::Connection) -> rusqlite::Result<u64> {
    let mut description = String::new();
    for name in HEAD_TABLES {
        description.push_str(name);
        description.push('\n');
        let mut columns = connection.prepare("SELECT * FROM pragma_table_info(?1)")?;
        let mut described: Vec<String> = columns
            .query_map([name], |row| {
                Ok((
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, i64>(5)?,
                ))
            })?
            .map(|column| {
                let (column_name, kind, not_null, default, primary_key) = column?;
                Ok(format!(
                    "  {column_name} {kind} {not_null} {} {primary_key}\n",
                    default.unwrap_or_default()
                ))
            })
            .collect::<rusqlite::Result<_>>()?;
        described.sort();
        for column in described {
            description.push_str(&column);
        }
    }
    Ok(fnv1a(&description))
}

/// FNV-1a, written out rather than taken from `DefaultHasher`, whose output Rust does not promise
/// to keep stable across releases.
fn fnv1a(input: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in input.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// `1` does not mean what this ledger would mean by it, so it is never taken at face value.
///
/// A store written before 0.42 carries `PRAGMA user_version = 1` from a different schema system,
/// which used it as a one-shot "this database has been initialized" flag rather than as a step
/// counter. Every store that any release up to and including 0.41 finished opening still carries
/// it, which is most stores in existence and was true of the first real one this was tested
/// against.
///
/// Read as a ledger version it says "the baseline is applied", and for a 0.42-shaped store that
/// happens to be true. For a **0.41**-shaped store it is false and the consequence is severe:
/// trusting it skips [`classify_by_shape`], which is where the refusal for that shape lives, so the
/// gate conversion runs against a table with no `gate_permission`, drops the two columns it did
/// read, and commits. The store is then stamped at head, so nothing will revisit it, and every
/// later read of `scheduled_jobs` fails with `no such column: gate_permission`. Reproduced end to
/// end before this guard existed; the only way back was the backup.
///
/// Distrusting it costs nothing, because this ledger cannot produce a `1`: [`apply`] always stamps
/// `MIGRATIONS.len()`, which `the_ledger_can_never_stamp_the_retired_flag` pins at two or more.
const RETIRED_INITIALIZED_FLAG: u32 = 1;

/// Apply everything [`plan`] found pending, and stamp the new version, in one transaction.
///
/// Foreign keys are suspended for the duration, and this is the reason the two halves are split
/// across two functions. `PRAGMA foreign_keys` is a **no-op inside a transaction**, so it has to be
/// set before `BEGIN`, which the transaction-owning half cannot do. SQLite's documented procedure
/// for the table changes `ALTER TABLE` cannot express (changing a column's type, adding or
/// removing `NOT NULL`, changing a default, dropping a constraint) is to build a new table, copy,
/// drop the old, and rename, and it requires enforcement off. With it on, `DROP TABLE sessions`
/// cascades through `messages`, `scratchpad_entries`, `scheduled_jobs` and `background_tasks`,
/// deleting the entire conversation history inside a transaction that then commits successfully,
/// with the pragma reading `1` throughout because the attempt to turn it off inside the transaction
/// is ignored. `PRAGMA defer_foreign_keys` does not help.
///
/// No shipped step rebuilds a table, so this changes nothing today. It is here now because
/// `apply`'s transaction boundary is itself a shipped decision: the first migration that needs a
/// rebuild would otherwise have to change it, and would probably not notice why it had to.
/// [`apply_steps`] runs `foreign_key_check` before committing, since nothing was enforcing
/// references while the steps ran.
pub(crate) fn apply(
    connection: &mut rusqlite::Connection,
    plan: Plan,
    context: &Context,
) -> std::result::Result<(), ApplyError> {
    if !plan.has_work() {
        return Ok(());
    }
    let applied = with_foreign_keys_suspended(connection, |connection| {
        apply_steps(connection, plan, context)
    })?;
    // After the commit, so a migration that rolled back is not reported as applied.
    for name in applied {
        tracing::info!("applied schema migration '{name}'");
    }
    Ok(())
}

/// Why [`apply`] failed, with what it left of the store: the copy taken before it is a second copy
/// of an unchanged store in one case and the only way back in the other.
#[derive(Debug)]
pub(crate) enum ApplyError {
    /// Nothing the migration did stayed: its transaction rolled back, or never began.
    RolledBack(MekaError),
    /// The migration committed, then the connection failed to be put back as it was.
    Committed(MekaError),
}

impl std::fmt::Display for ApplyError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::RolledBack(error) | Self::Committed(error) => error.fmt(formatter),
        }
    }
}

impl From<ApplyError> for MekaError {
    fn from(failure: ApplyError) -> Self {
        match failure {
            ApplyError::RolledBack(error) | ApplyError::Committed(error) => error,
        }
    }
}

/// Run `work` with foreign-key enforcement off, and restore it whichever way that goes.
///
/// Separated from [`apply`] so the property can be tested rather than argued for. The thing that
/// has to be true is "a step that rebuilds a table does not cascade-delete its children", and no
/// shipped migration rebuilds one, so with the suspension inlined there is nothing a test can
/// reach. A closure lets a test hand in the rebuild that does not exist in `MIGRATIONS`.
///
/// The restore is not optional and not best-effort. This connection goes on to serve the whole
/// process, and every write after this point expects enforcement to be live; a failure to put it
/// back is reported even when the migration itself succeeded, and logged even when the migration
/// failed too and its error is the one returned.
///
/// A panic inside a step is the one path that skips the restore. No shipped step can panic (none
/// indexes, slices or unwraps), and a future one must not either; that is part of what "a migration
/// is frozen and self-contained" buys.
///
/// `work` failing is a migration that rolled back, which [`apply_steps`] makes so by owning its
/// transaction; only the restore can fail after a commit.
fn with_foreign_keys_suspended<T>(
    connection: &mut rusqlite::Connection,
    work: impl FnOnce(&mut rusqlite::Connection) -> Result<T>,
) -> std::result::Result<T, ApplyError> {
    connection
        .execute_batch("PRAGMA foreign_keys = OFF;")
        .map_err(|error| {
            ApplyError::RolledBack(MekaError::Database(format!(
                "failed to suspend foreign keys for the schema migration: {error}. Nothing has been \
                 changed"
            )))
        })?;
    let outcome = work(connection);
    let restored = connection.execute_batch("PRAGMA foreign_keys = ON;");
    // Said out loud even when the migration is the thing that failed. Returning only the migration
    // error is right (it is the more useful message and the reason the caller is unwinding), but
    // dropping this one silently would hide that the connection is now unsafe as well.
    if let Err(error) = &restored {
        tracing::error!(
            "failed to re-enable foreign keys after the schema migration: {error}; restart Meka"
        );
    }
    let outcome = outcome.map_err(ApplyError::RolledBack)?;
    restored.map_err(|error| {
        ApplyError::Committed(MekaError::Database(format!(
            "the schema migration committed but failed to re-enable foreign keys on this \
             connection: {error}; restart Meka"
        )))
    })?;
    Ok(outcome)
}

/// The transaction half. `Immediate`, so the write lock is taken at `BEGIN` rather than on the
/// first write: under WAL a deferred transaction that upgrades later can return `SQLITE_BUSY`
/// without consulting the busy handler at all, which is the same reason [`crate::memory`]
/// gives for its own writes.
fn apply_steps(
    connection: &mut rusqlite::Connection,
    plan: Plan,
    context: &Context,
) -> Result<Vec<&'static str>> {
    let transaction = connection
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|error| {
            MekaError::Database(format!("failed to begin the schema migration: {error}"))
        })?;
    // Counted before as well as after, so what fails the migration is damage *it* caused rather
    // than damage it inherited. A store that already carries a dangling reference, which takes
    // hand-editing to arrange because enforcement is on for every normal write, would otherwise be
    // refused every start forever with no way forward.
    let dangling_before = count_dangling_references(&transaction)?;
    let mut applied = Vec::new();
    for (index, migration) in MIGRATIONS.iter().enumerate().skip(plan.from as usize) {
        match &migration.step {
            Step::Sql(sql) => transaction.execute_batch(sql),
            Step::Rust(step) => step(&transaction),
            Step::Contextual(step) => step(&transaction, context),
        }
        .map_err(|error| {
            MekaError::Database(format!(
                "schema migration {} ('{}') failed: {}. The store is unchanged",
                index + 1,
                migration.name,
                error
            ))
        })?;
        applied.push(migration.name);
    }
    // The price of suspending enforcement: a step that orphaned a row would otherwise commit it
    // silently, and the damage would only surface much later as a row pointing at a parent that is
    // not there.
    let dangling_after = count_dangling_references(&transaction)?;
    if dangling_after > dangling_before {
        return Err(MekaError::Database(format!(
            "the schema migration would have left {} row(s) referring to a parent that is not \
             there, so it was rolled back. The store is unchanged",
            dangling_after - dangling_before
        )));
    }
    if dangling_before > 0 {
        tracing::warn!(
            "this store already carried {dangling_before} row(s) referring to a parent that is not \
             there; the migration left them as they were"
        );
    }
    set_user_version(&transaction, plan.head)?;
    transaction.commit().map_err(|error| {
        MekaError::Database(format!(
            "failed to commit the schema migration: {error}. The store is unchanged"
        ))
    })?;
    Ok(applied)
}

/// How many rows point at a parent row that is not there.
///
/// A full scan of every foreign key in the store, so it is run twice per migration and not at all
/// when there is nothing to do. `pragma_foreign_key_check` reports one row per violation; only the
/// count is wanted here, because the migration is refused wholesale either way.
fn count_dangling_references(transaction: &rusqlite::Transaction<'_>) -> Result<i64> {
    transaction
        .query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |row| {
            row.get(0)
        })
        .map_err(|error| {
            MekaError::Database(format!(
                "failed to check foreign keys during the schema migration: {error}. The store is \
                 unchanged"
            ))
        })
}

fn user_version(connection: &rusqlite::Connection) -> Result<u32> {
    connection
        .query_row("SELECT * FROM pragma_user_version", [], |row| {
            row.get::<_, i64>(0)
        })
        // Clamped rather than trusted: the column is a signed 32-bit slot anyone can write, and a
        // negative value would otherwise wrap into a huge version and read as "newer than this
        // binary".
        .map(|version| version.max(0) as u32)
        .map_err(|error| {
            MekaError::Database(format!(
                "failed to read the store's schema version: {error}"
            ))
        })
}

fn set_user_version(transaction: &rusqlite::Transaction<'_>, version: u32) -> Result<()> {
    // Formatted rather than bound because pragmas do not accept bind parameters at all
    // (`PRAGMA user_version = ?` is a parse error). Not an injection surface, and not a candidate
    // for being "fixed" into a bound parameter later: `version` is a `u32` this module computed
    // from `MIGRATIONS.len()` and no caller can influence it.
    transaction
        .execute_batch(&format!("PRAGMA user_version = {version};"))
        .map_err(|error| {
            MekaError::Database(format!("failed to record the new schema version: {error}"))
        })
}

/// Name the file a refusal is about.
///
/// Every refusal here is a *stop*, and the reader's next move is to go look at the store. Saying
/// "this store" leaves them to work out which file that is, and the answer is not obvious: Meka
/// creates one on any invocation while `config.toml` appears only once a provider is added, so a
/// machine that ran an old Meka once and was never configured has a store the user has no reason to
/// believe in. Told "this store is in the 0.41 shape" there, the honest reading is that Meka is
/// wrong. Named, it is a file they can look at.
///
/// `Connection::path` is rusqlite's own, so this stays inside what a migration may call. An
/// in-memory store reports an empty path rather than `None`, hence both arms.
fn store_name(connection: &rusqlite::Connection) -> &str {
    match connection.path() {
        Some(path) if !path.is_empty() => path,
        _ => "the session store",
    }
}

/// Decide what a store already is by looking at it, for the versions that cannot be trusted.
///
/// Reached when `user_version` is 0 (never stamped) or [`RETIRED_INITIALIZED_FLAG`] (stamped by a
/// system that meant something else by it). The answer is stamped by [`apply`], so this runs once
/// per store and never again: it is the whole of the adoption problem, and it is why the ban on
/// version knowledge everywhere else costs nothing.
///
/// Markers first, each the column or table that the release in question introduced. `sessions` has
/// existed for as long as Meka has had a store, so its absence means there is nothing of Meka's
/// here. `gate_permission` is what 0.42 added, so a `scheduled_jobs` without it is exactly 0.41.
///
/// Then completeness, because returning `1` asserts that *everything* the baseline creates is
/// already there, and the old code that would have quietly filled a gap is gone: it ran
/// `CREATE TABLE IF NOT EXISTS` for every object on every open. It also ran them as six separate
/// statements in autocommit, so a first run of any pre-0.43 release interrupted partway leaves
/// exactly this state, with `background_tasks` and the memory tables likeliest because they were
/// last. Without the check such a store is stamped at head with a table still missing, which
/// nothing will ever revisit. Refusing names what is wrong instead.
fn classify_by_shape(connection: &rusqlite::Connection) -> Result<u32> {
    // Not a Meka store: an empty file, or one carrying tables Meka did not write. Nothing to carry
    // forward either way, so build the schema alongside whatever is already there, which is what
    // every release before this one did to such a file too.
    if table_columns(connection, "sessions")?.is_empty() {
        return Ok(0);
    }
    // A store holding `schedules` has run the step that renamed `scheduled_jobs` to it, so it is
    // past 0.42 and the two refusals below, which read the old table, are not its to answer.
    let schedules = !table_columns(connection, "schedules")?.is_empty();
    let columns = table_columns(connection, "scheduled_jobs")?;
    if !schedules && columns.is_empty() {
        return Err(MekaError::Database(format!(
            "{} has tables but no `scheduled_jobs`, so it predates 0.42 and this Meka cannot bring \
             it forward. Nothing has been changed. Run the 0.42 release against it once, then this \
             one",
            store_name(connection)
        )));
    }
    if !schedules && !columns.iter().any(|column| column == "gate_permission") {
        return Err(MekaError::Database(format!(
            "{} is in the 0.41 shape, which this Meka cannot bring forward. Nothing has been \
             changed. Run `migrate-0.41-to-0.42.py`, attached to the 0.42 release, once; every \
             upgrade after that is automatic",
            store_name(connection)
        )));
    }
    let mut missing = Vec::new();
    for names in BASELINE_OBJECTS {
        let mut found = false;
        for name in *names {
            let present: i64 = connection
                .query_row(
                    "SELECT count(*) FROM sqlite_master WHERE name = ?1",
                    [name],
                    |row| row.get(0),
                )
                .map_err(|error| {
                    MekaError::Database(format!("failed to inspect the store's objects: {error}"))
                })?;
            if present > 0 {
                found = true;
                break;
            }
        }
        // Reported under the baseline's own name. A store that reaches here has none of the later
        // ones either, and naming a table this Meka would create under a different name would send
        // the reader looking for the wrong thing in their backup.
        if !found && let Some(baseline) = names.first() {
            missing.push(*baseline);
        }
    }
    if !missing.is_empty() {
        return Err(MekaError::Database(format!(
            "{} is missing {}, which every release from 0.42 creates, so it was probably left \
             half-built by an interrupted first run. Nothing has been changed. Move it aside and \
             let Meka build a new one",
            store_name(connection),
            missing.join(", ")
        )));
    }
    // Every frozen step that names `scheduled_jobs` comes before the step that renamed it, and
    // none may replay over a store holding `schedules`. Asked ahead of the earlier renames'
    // floors, since a store past this one is past theirs too.
    if schedules {
        return version_after(SCHEDULES_TAKE_THEIR_NAME);
    }
    // A store holding `recall_entries` has run the step that renamed `prompt_history` to it, and
    // `prompt_history_is_in_the_ledger`, frozen, would make the old table again beside it.
    let recall_entries: i64 = connection
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = 'recall_entries'",
            [],
            |row| row.get(0),
        )
        .map_err(|error| {
            MekaError::Database(format!("failed to inspect the store's objects: {error}"))
        })?;
    if recall_entries > 0 {
        return version_after(RECALL_ENTRIES_TAKE_THEIR_NAME);
    }
    // A store with no `provider_credentials` object at all, table or view, has run
    // `names_follow_the_vocabulary`, the one step that removes it: the baseline creates the table,
    // the completeness check refuses a store without it, and every shape from
    // `credentials_belong_to_accounts` up to that step carries the view. Such a store is
    // classified there rather than at the baseline, because the steps before it name the columns
    // that step renamed (`sessions_name_their_provider` reads the view, the 0.46 conversions read
    // `messages.role`) and a replay over the renamed store fails on the first of them. Skipping
    // them loses nothing: each is a guarded no-op over data it already converted. A later step
    // that renames or drops an object a frozen step names must move this floor to a marker of its
    // own; see the module docs.
    let provider_credentials: i64 = connection
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE name = 'provider_credentials'",
            [],
            |row| row.get(0),
        )
        .map_err(|error| {
            MekaError::Database(format!("failed to inspect the store's objects: {error}"))
        })?;
    if provider_credentials == 0 {
        return version_after(NAMES_FOLLOW_THE_VOCABULARY);
    }
    Ok(1)
}

/// The version a store is at once the named entry has run: its index in the ledger plus one.
fn version_after(name: &str) -> Result<u32> {
    MIGRATIONS
        .iter()
        .position(|migration| migration.name == name)
        .map(|index| index as u32 + 1)
        .ok_or_else(|| MekaError::Database(format!("no migration named '{name}' in the ledger")))
}

/// Every **table** [`BASELINE_0_42`] creates, by the name it appears under in `sqlite_master`.
///
/// Tables only, deliberately. A missing table means the store is not at the baseline and the
/// classification would be a lie; a missing *index* means the same queries return the same answers
/// more slowly, and refusing to start over one would be worse than the problem. The seven indexes
/// the baseline creates are therefore not checked, and not repaired either: nothing puts a dropped
/// one back. That is a real if small regression, accepted because the alternative is the
/// declare-and-heal pattern the ledger exists to replace.
///
/// Read by [`classify_by_shape`] to check that a store claiming to be at the baseline really is.
/// Deliberately a separate list rather than parsed out of the SQL: it is the *question* asked of an
/// old store, which is frozen for the same reason the migration is, whereas the SQL is the answer
/// given to a new one. A later migration that adds a table does not belong here.
///
/// Each entry is every name the object may legitimately appear under, first the baseline's. More
/// than one only where a later step **renamed** a table the baseline created, because the question
/// this list asks is whether the store was fully built rather than left half written, and a rename
/// does not make it less so. A store that was carried forward and then lost its `user_version`
/// shows the new name, and refusing it would tell the user their complete store was half-built.
/// This is the one list allowed to know that, for the reason [`classify_by_shape`] gives about
/// itself.
const BASELINE_OBJECTS: &[&[&str]] = &[
    &["background_tasks"],
    // Renamed by `mcp_credentials_hold_every_kind` once it held more than OAuth bundles.
    &["mcp_oauth_credentials", "mcp_credentials"],
    &["memories"],
    &["memories_fts"],
    &["messages"],
    // Renamed by `credentials_belong_to_accounts`, which left the old name as a view until
    // `names_follow_the_vocabulary` dropped it; see both steps for why.
    &["provider_credentials", "account_credentials"],
    // Renamed by `schedules_take_their_name`.
    &["scheduled_jobs", "schedules"],
    &["sessions"],
    // Renamed by `names_follow_the_vocabulary`.
    &["tool_outputs", "scratchpad_entries"],
];

fn table_columns(connection: &rusqlite::Connection, table: &str) -> Result<Vec<String>> {
    let mut statement = connection
        .prepare("SELECT name FROM pragma_table_info(?1)")
        .map_err(|error| MekaError::Database(format!("failed to inspect `{table}`: {error}")))?;
    let names = statement
        .query_map([table], |row| row.get::<_, String>(0))
        .and_then(|rows| rows.collect::<rusqlite::Result<Vec<_>>>())
        .map_err(|error| MekaError::Database(format!("failed to inspect `{table}`: {error}")))?;
    Ok(names)
}

/// Every table, index and virtual table as 0.42 left them.
///
/// A fresh install runs this and then every step after it, so the schema a new store gets is
/// produced by the same code path an upgraded one goes through. That replay is the point: two
/// separate definitions of "the current schema" drift, and
/// `a_fresh_store_and_an_upgraded_one_have_the_same_schema` is what proves this one cannot.
///
/// The FTS *triggers* are deliberately absent. `crate::memory`'s `sync_triggers` owns their
/// creation and reconciles them on every open, and a `CREATE TRIGGER IF NOT EXISTS` here would put
/// a trigger that had gone missing back before that comparison could notice, which is a silent
/// index desync.
const BASELINE_0_42: &str = "
    CREATE TABLE IF NOT EXISTS sessions (
        id TEXT PRIMARY KEY,
        created_at TEXT NOT NULL,
        updated_at TEXT NOT NULL,
        parent_session_id TEXT REFERENCES sessions(id) ON DELETE CASCADE,
        cwd TEXT,
        permission TEXT,
        capabilities_json TEXT,
        token_id TEXT,
        additional_roots_json TEXT,
        subagent_spec_json TEXT,
        stat_turns INTEGER NOT NULL DEFAULT 0,
        stat_input_tokens INTEGER NOT NULL DEFAULT 0,
        stat_output_tokens INTEGER NOT NULL DEFAULT 0,
        stat_cache_creation_input_tokens INTEGER NOT NULL DEFAULT 0,
        stat_cache_read_input_tokens INTEGER NOT NULL DEFAULT 0,
        stat_redactions INTEGER NOT NULL DEFAULT 0,
        stat_redacted_images INTEGER NOT NULL DEFAULT 0,
        stat_redacted_bytes INTEGER NOT NULL DEFAULT 0
    );

    CREATE INDEX IF NOT EXISTS idx_sessions_updated_at ON sessions(updated_at);

    CREATE INDEX IF NOT EXISTS idx_sessions_parent ON sessions(parent_session_id);

    CREATE TABLE IF NOT EXISTS messages (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
        role TEXT NOT NULL,
        content TEXT NOT NULL,
        created_at TEXT NOT NULL
    );

    CREATE INDEX IF NOT EXISTS idx_messages_session_id ON messages(session_id);

    CREATE TABLE IF NOT EXISTS provider_credentials (
        profile TEXT PRIMARY KEY,
        credentials_json TEXT NOT NULL,
        updated_at TEXT NOT NULL
    );

    CREATE TABLE IF NOT EXISTS mcp_oauth_credentials (
        server_name TEXT PRIMARY KEY,
        credentials_json TEXT NOT NULL,
        updated_at TEXT NOT NULL
    );

    CREATE TABLE IF NOT EXISTS tool_outputs (
        session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
        name TEXT NOT NULL,
        content TEXT NOT NULL,
        created_at TEXT NOT NULL,
        PRIMARY KEY (session_id, name)
    );

    CREATE TABLE IF NOT EXISTS scheduled_jobs (
        id                TEXT PRIMARY KEY,
        session_id        TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
        kind              TEXT NOT NULL,
        spec              TEXT NOT NULL,
        prompt            TEXT NOT NULL,
        gate_command      TEXT,
        gate_fire         TEXT,
        gate_last_output  TEXT,
        gate_permission   TEXT,
        isolated          INTEGER NOT NULL DEFAULT 0,
        created_at        TEXT NOT NULL,
        last_fired_at     TEXT,
        next_fire_at      TEXT NOT NULL
    );

    CREATE INDEX IF NOT EXISTS idx_scheduled_jobs_next_fire ON scheduled_jobs(next_fire_at);

    CREATE INDEX IF NOT EXISTS idx_scheduled_jobs_session ON scheduled_jobs(session_id);

    CREATE TABLE IF NOT EXISTS background_tasks (
        id                TEXT PRIMARY KEY,
        session_id        TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
        tool_name         TEXT NOT NULL,
        label             TEXT NOT NULL,
        status            TEXT NOT NULL,
        outcome           TEXT,
        scratchpad_name   TEXT,
        started_at        TEXT NOT NULL,
        finished_at       TEXT,
        delivered_at      TEXT
    );

    CREATE INDEX IF NOT EXISTS idx_background_tasks_session_status
        ON background_tasks(session_id, status);

    CREATE TABLE IF NOT EXISTS memories (
        id           INTEGER PRIMARY KEY,
        name         TEXT NOT NULL UNIQUE COLLATE NOCASE,
        description  TEXT NOT NULL,
        tags         TEXT NOT NULL DEFAULT '',
        body         TEXT NOT NULL DEFAULT '',
        priority     INTEGER NOT NULL DEFAULT 5,
        recorded_at  TEXT NOT NULL,
        updated_at   TEXT NOT NULL,
        read_count   INTEGER NOT NULL DEFAULT 0,
        last_read_at TEXT
    );

    CREATE INDEX IF NOT EXISTS memories_rank ON memories(priority, recorded_at DESC);

    CREATE VIRTUAL TABLE IF NOT EXISTS memories_fts USING fts5(
        name,
        description,
        tags,
        body,
        content = 'memories',
        content_rowid = 'id',
        tokenize = 'porter unicode61'
    );
";

/// 0.43: a gate becomes `gate_kind` plus a JSON `gate_spec`, and a due occurrence is leased.
///
/// Both old values were written only by Meka, so the predicate mapping is a rename rather than a
/// guess.
fn gates_become_kind_and_spec(transaction: &rusqlite::Transaction<'_>) -> rusqlite::Result<()> {
    let columns: Vec<String> = {
        let mut statement = transaction.prepare("SELECT name FROM pragma_table_info(?1)")?;
        let rows = statement.query_map(["scheduled_jobs"], |row| row.get::<_, String>(0))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    let has = |column: &str| columns.iter().any(|existing| existing == column);

    for (column, statement) in [
        (
            "gate_kind",
            "ALTER TABLE scheduled_jobs ADD COLUMN gate_kind TEXT",
        ),
        (
            "gate_spec",
            "ALTER TABLE scheduled_jobs ADD COLUMN gate_spec TEXT",
        ),
        (
            "claimed_by",
            "ALTER TABLE scheduled_jobs ADD COLUMN claimed_by TEXT",
        ),
        (
            "claimed_until",
            "ALTER TABLE scheduled_jobs ADD COLUMN claimed_until TEXT",
        ),
        (
            "attempts",
            "ALTER TABLE scheduled_jobs ADD COLUMN attempts INTEGER NOT NULL DEFAULT 0",
        ),
    ] {
        if !has(column) {
            transaction.execute_batch(statement)?;
        }
    }

    // A store whose gates are already in the new shape, which is what a hand-run of the retired
    // script leaves behind. The lease columns above are still worth reaching, because an early
    // build of that script added the gate columns without them.
    if !has("gate_command") {
        return Ok(());
    }

    let mut unconvertible: Vec<String> = Vec::new();
    {
        let mut statement = transaction.prepare(
            "SELECT id, gate_command, gate_fire FROM scheduled_jobs \
             WHERE gate_command IS NOT NULL OR gate_fire IS NOT NULL",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<String>>(2)?,
            ))
        })?;
        for row in rows {
            let (id, command, fire) = row?;
            let converted = match (command, fire) {
                (Some(command), Some(fire)) => predicate_for(&fire).map(|predicate| {
                    // Built through `serde_json` rather than by hand because a gate command is
                    // arbitrary user text: quotes, newlines and non-ASCII all have to survive, and
                    // hand-rolled escaping is where that goes wrong. The *shape* is inlined
                    // deliberately, mirroring `GateSpec` as it stands today without borrowing it;
                    // see the module docs on frozen dependencies.
                    serde_json::json!({ "shell": { "command": command }, "when": predicate })
                        .to_string()
                }),
                _ => None,
            };
            match converted {
                Some(spec) => {
                    transaction.execute(
                        "UPDATE scheduled_jobs SET gate_kind = 'shell', gate_spec = ?2 \
                         WHERE id = ?1",
                        rusqlite::params![id, spec],
                    )?;
                }
                // A row 0.42 refused to load: a half-written gate, or a `gate_fire` value it did
                // not recognise. Preserved in exactly the state it was already in rather than
                // guessed at or deleted, by setting `gate_kind` and leaving `gate_spec` null, which
                // the reader's existing corrupt-row rule refuses the same way 0.42's did. Getting
                // this wrong is expensive and silent in one specific direction: leaving both null
                // reads as *no gate at all*, which turns a watcher that never fired into a timer
                // that fires every interval.
                None => {
                    transaction.execute(
                        "UPDATE scheduled_jobs SET gate_kind = 'shell', gate_spec = NULL \
                         WHERE id = ?1",
                        rusqlite::params![&id],
                    )?;
                    unconvertible.push(id);
                }
            }
        }
    }

    transaction.execute_batch(
        "ALTER TABLE scheduled_jobs DROP COLUMN gate_command;
         ALTER TABLE scheduled_jobs DROP COLUMN gate_fire;",
    )?;

    if !unconvertible.is_empty() {
        tracing::warn!(
            "{} scheduled job(s) had a gate that could not be read and stay inert, as the previous \
             release left them: {}. They will not fire or appear in `meka schedule list`; recreate \
             them from the pre-migration backup if you still want them",
            unconvertible.len(),
            unconvertible.join(", ")
        );
    }
    Ok(())
}

/// 0.44: a session records the provider profile it runs with.
///
/// The column is `NOT NULL` because every session created from here on has a resolved profile at
/// the moment it is written, so the readers get to assume one unconditionally. Existing rows have
/// no such fact to recover, and this is the only place allowed to invent one.
///
/// The value is whatever the caller resolved as the default. When nothing resolved, the sole stored
/// credential is a better guess than nothing: a store with sessions in it was used, and a single
/// credential is almost certainly the profile that ran them. Two or more cannot be told apart from
/// here, so those fall through to the empty string, which no configured profile can be named and so
/// resolves to the refusal a deleted profile already produces.
#[allow(
    clippy::uninlined_format_args,
    reason = "a released migration body is frozen; the ledger digests it byte for byte"
)]
fn sessions_name_their_provider(
    transaction: &rusqlite::Transaction<'_>,
    context: &Context,
) -> rusqlite::Result<()> {
    let columns = {
        let mut statement = transaction.prepare("SELECT name FROM pragma_table_info(?1)")?;
        let rows = statement.query_map(["sessions"], |row| row.get::<_, String>(0))?;
        rows.collect::<rusqlite::Result<Vec<String>>>()?
    };
    // Guarded rather than bare, so a store that lost its `user_version` and replays this step does
    // not fail with `duplicate column name` and refuse to open on every start afterwards.
    if !columns.iter().any(|column| column == "provider") {
        transaction
            .execute_batch("ALTER TABLE sessions ADD COLUMN provider TEXT NOT NULL DEFAULT ''")?;
    }

    // Refused, not guessed. An unreadable `config.toml` means the caller could not tell us what
    // these sessions should adopt, and this step gets one attempt: it runs once, `user_version`
    // moves with it, and every row it stamps against no profile stays that way. Erroring aborts the
    // transaction, so the store is untouched and a later run with a readable config migrates it
    // correctly. The `ALTER TABLE` above is inside the same transaction and goes with it.
    if context.config_unreadable {
        let carried: i64 = transaction.query_row(
            "SELECT COUNT(*) FROM sessions WHERE provider = ''",
            [],
            |row| row.get(0),
        )?;
        if carried > 0 {
            // `InvalidParameterName` carries an arbitrary message, which is the idiom `session.rs`
            // already uses to surface a non-SQLite failure through a `rusqlite::Result`. Its
            // `Display` prefixes the variant name, which reads oddly here but is the price of the
            // one variant available without enabling a rusqlite feature for a single error path.
            return Err(rusqlite::Error::InvalidParameterName(format!(
                "cannot record a provider for {} carried-forward session(s) while config.toml \
                 cannot be read; fix the file and start Meka again",
                carried
            )));
        }
    }

    let adopted = if context.default_provider.is_empty() {
        sole_credential(transaction)?.unwrap_or_default()
    } else {
        context.default_provider.clone()
    };
    if adopted.is_empty() {
        // Only when there is something to say. Warning unconditionally fired on the literal first
        // run of a fresh install, where the sessions table is empty and there is nothing to leave
        // without a provider, and on every `meka provider add` before a default exists. A warning
        // that appears when nothing is wrong teaches the reader to ignore the one that matters.
        let stranded: i64 = transaction.query_row(
            "SELECT COUNT(*) FROM sessions WHERE provider = ''",
            [],
            |row| row.get(0),
        )?;
        if stranded > 0 {
            tracing::warn!(
                "no provider profile could be resolved, so {} existing session(s) were left \
                 without one. Configure a provider, then resume each with --provider once to \
                 record which it runs on",
                stranded
            );
        }
        return Ok(());
    }
    // Only the rows that have nothing, which is what makes a replay a no-op rather than a rewrite
    // of a session someone has since moved to another profile.
    let adopting = transaction.execute(
        "UPDATE sessions SET provider = ?1 WHERE provider = ''",
        rusqlite::params![&adopted],
    )?;
    // Said out loud, because for anyone with more than one account this is a guess. The alternative
    // was leaving these sessions unresumable, so adopting is right; doing it silently is not, since
    // a session that actually ran on the other account now names this one and resuming it bills
    // here. `info!` and not `warn!` because it is a one-time lifecycle signpost that is simply
    // correct for a single-profile install, and a warning that cries wolf for most readers is one
    // the rest learn to skip.
    if adopting > 0 {
        tracing::info!(
            "recorded provider profile '{}' on {} session(s) that predate Meka recording one. \
             Resume any that ran on a different profile once with --provider <name> to correct it",
            adopted,
            adopting
        );
    }
    Ok(())
}

/// One table for every MCP secret, not only the OAuth ones.
///
/// `mcp_oauth_credentials` was named for the only kind it could hold. A server's static bearer and
/// its `client_secret` stopped being config keys in this release and land here beside the OAuth
/// bundles, so the name had become a lie about its own contents.
///
/// `kind` is what a reader consults to know how to interpret `secret`, and it exists so that
/// nothing has to guess from the value's shape. Sniffing would be the same mistake as version
/// sniffing: a rule about what some other component's JSON happens to look like, which goes stale
/// with nothing to notice. The column is `secret` rather than the old `credentials_json` because
/// only one of the three kinds is JSON; a bearer and a client secret are the string itself.
///
/// **The key is `(server_name, kind)`, and that is the whole reason this is a rebuild rather than a
/// rename.** One server can hold two secrets at once: `McpAuthConfig::OAuth` takes an optional
/// `client_secret`, so a confidential client has a long-lived secret *and* the refreshable bundle
/// obtained with it. Under the old `server_name` primary key those two collide, and the first token
/// refresh silently overwrites the client secret. That server then works until the refresh and
/// fails afterwards, which is about the worst shape a failure can take. SQLite cannot alter a
/// primary key, so the table is built anew and the rows copied across.
///
/// Every row that already exists came from the authorization-code flow, which is the only one that
/// ever persisted anything, so they all copy over as `oauth` and there is nothing to work out.
///
/// [`mcp_credentials_exist_on_every_store`] repeats this conversion verbatim, and the duplication
/// is the point rather than an oversight: that step reaches stores this one was renumbered past,
/// and each entry is frozen on its own, so neither may borrow the other's body. The visible cost is
/// that `cargo mutants` reports replacing *this* function with `Ok(())` as a surviving mutant,
/// because the later step puts the table back. Belt and braces, deliberately, on the one table
/// whose absence took down every MCP connection.
fn mcp_credentials_hold_every_kind(
    transaction: &rusqlite::Transaction<'_>,
) -> rusqlite::Result<()> {
    let table_exists = |name: &str| -> rusqlite::Result<bool> {
        let count: i64 = transaction.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
            [name],
            |row| row.get(0),
        )?;
        Ok(count > 0)
    };

    // Guarded on the target for the reason the module docs give: a store that lost its
    // `user_version` replays every step after the baseline, and a second pass would otherwise fail
    // on `CREATE TABLE` and refuse that store on every start afterwards.
    if table_exists("mcp_credentials")? {
        return Ok(());
    }
    transaction.execute_batch(
        "CREATE TABLE mcp_credentials (
            server_name TEXT NOT NULL,
            kind        TEXT NOT NULL,
            secret      TEXT NOT NULL,
            updated_at  TEXT NOT NULL,
            PRIMARY KEY (server_name, kind)
        )",
    )?;
    // Absent only for a store built by a release that never created it, which the baseline check in
    // `classify_by_shape` has already ruled out for anything this reaches. Guarded anyway, because
    // a step that assumes its predecessor's output is the assumption the replay rule exists to
    // break.
    if table_exists("mcp_oauth_credentials")? {
        transaction.execute_batch(
            "INSERT INTO mcp_credentials (server_name, kind, secret, updated_at)
             SELECT server_name, 'oauth', credentials_json, updated_at FROM mcp_oauth_credentials",
        )?;
        transaction.execute_batch("DROP TABLE mcp_oauth_credentials")?;
    }
    Ok(())
}

/// Add the two columns that hold a session's per-session model and endpoint.
///
/// Nullable with no backfill, and that is the correct value rather than a shortcut: absent means
/// "whatever the profile says", which is exactly what every session written before these columns
/// existed did. There is nothing to convert.
///
/// **Superseded by [`sessions_forget_their_model_overrides`], and kept anyway.** The columns lasted
/// one unreleased cycle before a profile became indivisible, so nothing shipped with them and the
/// obvious move was to delete this entry outright. That is wrong, and the reason is the whole point
/// of a positional ledger: `user_version` is an *index*, so removing an entry renumbers every entry
/// after it, and a store stamped anywhere between the hole and the new head silently skips a step
/// it never ran while claiming to be current. A development store sitting at 4 lost
/// `mcp_credentials_hold_every_kind` exactly that way, then stamped itself finished so nothing
/// would ever revisit it. An entry is frozen once *any* store has run it, which is not the same
/// thing as having shipped; append a reversal instead.
///
/// A consequence worth stating, because it looks like a coverage hole and is not: this body is now
/// net-inert on every path, since step 6 drops exactly what it adds. `cargo mutants` therefore
/// reports replacing it with `Ok(())` as a surviving mutant, and no test can kill it. The entry
/// still has to be here, holding index 3 so nothing after it moves.
fn sessions_record_their_model_overrides(
    transaction: &rusqlite::Transaction<'_>,
) -> rusqlite::Result<()> {
    let columns = {
        let mut statement = transaction.prepare("SELECT name FROM pragma_table_info(?1)")?;
        let rows = statement.query_map(["sessions"], |row| row.get::<_, String>(0))?;
        rows.collect::<rusqlite::Result<Vec<String>>>()?
    };
    // Guarded for the reason the module docs give: a store that lost its `user_version` replays
    // every step after the baseline, and a bare `ADD COLUMN` would then refuse it forever.
    if !columns.iter().any(|column| column == "model_override") {
        transaction.execute_batch("ALTER TABLE sessions ADD COLUMN model_override TEXT")?;
    }
    if !columns.iter().any(|column| column == "base_url_override") {
        transaction.execute_batch("ALTER TABLE sessions ADD COLUMN base_url_override TEXT")?;
    }
    Ok(())
}

/// 0.44: a session records the profile it runs on and nothing else.
///
/// A provider profile is an indivisible bundle, so a session names one rather than carrying a
/// rewritten copy of part of it. The two columns held the copy; they are dropped rather than left
/// inert for the reason [`scheduled_jobs_forget_isolation`] gives about `isolated`.
///
/// Nothing is converted. A row that pinned a model was pinning it *at its profile's own endpoint*,
/// so the profile still describes where that conversation was had; what is lost is a model
/// override, which was only ever expressible for one unreleased cycle.
fn sessions_forget_their_model_overrides(
    transaction: &rusqlite::Transaction<'_>,
) -> rusqlite::Result<()> {
    let columns: Vec<String> = {
        let mut statement = transaction.prepare("SELECT name FROM pragma_table_info(?1)")?;
        let rows = statement.query_map(["sessions"], |row| row.get::<_, String>(0))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    // Guarded on each column independently, so a store that lost its `user_version` and replays
    // this step does not fail on `no such column` and refuse to open ever afterwards.
    if columns.iter().any(|column| column == "model_override") {
        transaction.execute_batch("ALTER TABLE sessions DROP COLUMN model_override")?;
    }
    if columns.iter().any(|column| column == "base_url_override") {
        transaction.execute_batch("ALTER TABLE sessions DROP COLUMN base_url_override")?;
    }
    Ok(())
}

/// Repair a store that a 0.44 development build renumbered past `mcp_credentials_hold_every_kind`.
///
/// That build deleted an entry from the middle of the ledger, which shifted this table's step down
/// one. A store stamped at the old index 4 was therefore judged to have already run it, skipped it,
/// and stamped itself current -- so every MCP connection failed with `no such table:
/// mcp_credentials` while the migration reported success.
///
/// Restoring the ledger's numbering fixes the *cause*, but not those stores: they are now stamped
/// past the step they missed, so nothing replays it. Appending is the only thing that reaches them,
/// which is the same reason the reversal above is appended rather than the entry being edited.
///
/// A no-op on every store that is not in that state, which is all of them but the ones that ran
/// that build. Deliberately self-contained rather than calling [`mcp_credentials_hold_every_kind`]:
/// each entry is frozen on its own, and a step that borrows another's body would start meaning
/// whatever that one meant later.
fn mcp_credentials_exist_on_every_store(
    transaction: &rusqlite::Transaction<'_>,
) -> rusqlite::Result<()> {
    let table_exists = |name: &str| -> rusqlite::Result<bool> {
        let count: i64 = transaction.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
            [name],
            |row| row.get(0),
        )?;
        Ok(count > 0)
    };

    if table_exists("mcp_credentials")? {
        return Ok(());
    }
    transaction.execute_batch(
        "CREATE TABLE mcp_credentials (
            server_name TEXT NOT NULL,
            kind        TEXT NOT NULL,
            secret      TEXT NOT NULL,
            updated_at  TEXT NOT NULL,
            PRIMARY KEY (server_name, kind)
        )",
    )?;
    if table_exists("mcp_oauth_credentials")? {
        transaction.execute_batch(
            "INSERT INTO mcp_credentials (server_name, kind, secret, updated_at)
             SELECT server_name, 'oauth', credentials_json, updated_at FROM mcp_oauth_credentials",
        )?;
        transaction.execute_batch("DROP TABLE mcp_oauth_credentials")?;
    }
    Ok(())
}

/// Separate "subscribers were told" from "the model was told" on a background task.
///
/// `delivered_at` answered both while they were the same instant: the poller stamped it, fired the
/// `task.finished` webhook, and ran the reporting turn in one pass. They stopped coinciding when an
/// outcome became able to wait for a turn rather than cause one, and one column cannot carry two
/// facts that no longer happen together -- leaving the stamp off to defer the model's copy also
/// re-fires the webhook on every poll.
///
/// The backfill copies the stamp across for every delivered row, recording that the outcome was
/// reported rather than that any endpoint received it: a screen, ACP or one-shot run has no
/// subscribers, and even `meka serve` sends only to endpoints subscribed at the time. The store
/// cannot know which, and this is the only answer available to it.
///
/// It changes no behavior. Every path that decides whether to announce also requires
/// `delivered_at IS NULL`, so a delivered row is never a candidate whatever this column says; the
/// value is visible only on `GET /v1/sessions/{id}/tasks`, whose field documents the same caveat.
/// A row still undelivered is left NULL, which is how a task interrupted before any host could
/// report it finally reaches a subscriber.
fn background_tasks_announce_before_they_deliver(
    transaction: &rusqlite::Transaction<'_>,
) -> rusqlite::Result<()> {
    let columns: Vec<String> = {
        let mut statement = transaction.prepare("SELECT name FROM pragma_table_info(?1)")?;
        let rows = statement.query_map(["background_tasks"], |row| row.get::<_, String>(0))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    if columns.iter().any(|column| column == "announced_at") {
        return Ok(());
    }

    transaction.execute_batch(
        "ALTER TABLE background_tasks ADD COLUMN announced_at TEXT;
         UPDATE background_tasks SET announced_at = delivered_at WHERE delivered_at IS NOT NULL;",
    )
}

/// 0.44: a scheduled job always fires in the session that created it.
///
/// `isolated` let a job run its turn in a fresh root session instead of the conversation that
/// created it. The flag was honored only by `meka serve`; the REPL and ACP each drive one
/// conversation per session and ran such a job in the open one, with a warning. It is gone, so
/// every host now does what two of the three already did.
///
/// Nothing is converted, because there is nothing to convert: a job's identity is its session, its
/// schedule and its prompt, and only where the turn landed changes. A row that carried `1` keeps
/// firing on exactly its old schedule, into the conversation it belongs to.
///
/// Dropping the column rather than leaving it inert is what earns every reader the right to stop
/// asking. The row decoder addresses columns by position, so a dead column is not free: it stays in
/// every `SELECT` list and every index below it counts around it, which is a standing invitation to
/// an off-by-one in a place where the symptom is a timestamp that will not parse.
fn scheduled_jobs_forget_isolation(
    transaction: &rusqlite::Transaction<'_>,
) -> rusqlite::Result<()> {
    let columns: Vec<String> = {
        let mut statement = transaction.prepare("SELECT name FROM pragma_table_info(?1)")?;
        let rows = statement.query_map(["scheduled_jobs"], |row| row.get::<_, String>(0))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    // Guarded for the reason the module docs give: a store that lost its `user_version` replays
    // every step after the baseline, and a bare `DROP COLUMN` on the second pass fails with
    // `no such column` and refuses that store on every start afterwards.
    if columns.iter().any(|column| column == "isolated") {
        transaction.execute_batch("ALTER TABLE scheduled_jobs DROP COLUMN isolated")?;
    }
    Ok(())
}

/// `sessions.provider` becomes `sessions.profile`.
///
/// A rename, not a conversion: the column held a profile name all along, and 0.46 renamed the
/// concept rather than the values. Guarded on the current column set for rule 3, and the replay
/// case has one more shape than usual. A store that lost its `user_version` replays
/// [`sessions_name_their_provider`], which finds no `provider` column and adds one back beside
/// `profile`; that re-added column is empty bookkeeping the frozen step cannot know is redundant,
/// so it is dropped here, and `profile` keeps what the user's sessions actually record.
fn sessions_record_their_profile(transaction: &rusqlite::Transaction<'_>) -> rusqlite::Result<()> {
    let columns: Vec<String> = {
        let mut statement = transaction.prepare("SELECT name FROM pragma_table_info(?1)")?;
        let rows = statement.query_map(["sessions"], |row| row.get::<_, String>(0))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    let has_provider = columns.iter().any(|column| column == "provider");
    let has_profile = columns.iter().any(|column| column == "profile");
    match (has_provider, has_profile) {
        (true, false) => {
            transaction.execute_batch("ALTER TABLE sessions RENAME COLUMN provider TO profile")?;
        }
        (true, true) => {
            transaction.execute_batch("ALTER TABLE sessions DROP COLUMN provider")?;
        }
        (false, _) => {}
    }
    Ok(())
}

/// `provider_credentials(profile, …)` becomes `account_credentials(account, …)`.
///
/// Same rename as [`sessions_record_their_profile`], one table over: the row was always keyed by
/// the name a login was run for, which 0.46 calls the account.
///
/// **The old name is kept as a view**, and that is not a reader's convenience: nothing outside this
/// module names it. It exists for rule 3. [`sessions_name_their_provider`] is frozen and, when no
/// default profile resolves, reads `provider_credentials` to guess one; a store that lost its
/// `user_version` replays that step over this shape, and without the view it would fail with `no
/// such table` and refuse to open on every start afterwards. The view answers the frozen query with
/// the account names, which the replay of [`sessions_record_their_profile`] then discards along
/// with the column they were stamped into.
///
/// [`names_follow_the_vocabulary`] drops the view again, and [`classify_by_shape`] classifies a
/// store without it past the frozen step, so the replay this view served never reaches the query.
fn credentials_belong_to_accounts(transaction: &rusqlite::Transaction<'_>) -> rusqlite::Result<()> {
    let object_type = |name: &str| -> rusqlite::Result<Option<String>> {
        let mut statement =
            transaction.prepare("SELECT type FROM sqlite_master WHERE name = ?1 LIMIT 1")?;
        let mut rows = statement.query([name])?;
        match rows.next()? {
            Some(row) => Ok(Some(row.get::<_, String>(0)?)),
            None => Ok(None),
        }
    };
    if object_type("account_credentials")?.is_none()
        && object_type("provider_credentials")?.as_deref() == Some("table")
    {
        transaction
            .execute_batch("ALTER TABLE provider_credentials RENAME TO account_credentials")?;
    }
    let columns: Vec<String> = {
        let mut statement = transaction.prepare("SELECT name FROM pragma_table_info(?1)")?;
        let rows = statement.query_map(["account_credentials"], |row| row.get::<_, String>(0))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    if columns.iter().any(|column| column == "profile")
        && !columns.iter().any(|column| column == "account")
    {
        transaction
            .execute_batch("ALTER TABLE account_credentials RENAME COLUMN profile TO account")?;
    }
    if object_type("provider_credentials")?.is_none() {
        transaction.execute_batch(
            "CREATE VIEW provider_credentials AS
                 SELECT account AS profile, credentials_json, updated_at FROM account_credentials",
        )?;
    }
    Ok(())
}

/// `sessions.approvals`, and the `ask` level's retirement.
///
/// `ask` rows become `none` with approvals on: every call asked before, and every call asks now. A
/// root row with no level adopts `context.default_permission`, which is what the process
/// would have run such a session at until now; a sub-agent's row is left alone, since its level
/// travels in `subagent_spec_json`. Each statement tests for the shape it converts from, so a
/// replay finds nothing to do.
fn sessions_carry_approvals(
    transaction: &rusqlite::Transaction<'_>,
    context: &Context,
) -> rusqlite::Result<()> {
    let columns: Vec<String> = {
        let mut statement = transaction.prepare("SELECT name FROM pragma_table_info(?1)")?;
        let rows = statement.query_map(["sessions"], |row| row.get::<_, String>(0))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    if !columns.iter().any(|column| column == "approvals") {
        transaction.execute_batch(
            "ALTER TABLE sessions ADD COLUMN approvals INTEGER NOT NULL DEFAULT 0",
        )?;
    }
    transaction.execute(
        "UPDATE sessions SET permission = 'none', approvals = 1 WHERE permission = 'ask'",
        [],
    )?;
    if !context.default_permission.is_empty() {
        transaction.execute(
            "UPDATE sessions SET permission = ?1
             WHERE permission IS NULL
               AND parent_session_id IS NULL
               AND subagent_spec_json IS NULL",
            [&context.default_permission],
        )?;
    }
    Ok(())
}

/// The turn's context block becomes its own content block on every stored user turn.
///
/// Until 0.46 a turn's user message was one text: Meka's `<context>…</context>` preamble, a blank
/// line, then the words as typed, and every reader that wanted the words cut the preamble off
/// again by looking for the closing tag. The block is typed now, and the split is made once here: a
/// text that opens with the preamble is divided at its closing tag into a `turn_context` block and
/// a `text` block, and the row moves to the JSON shape (`user_blocks`) that carries more than
/// text. A row that never carried the preamble, or already opens with a `turn_context` block, is
/// left alone, so a replay finds nothing to do.
fn user_turns_carry_their_context_as_a_block(
    transaction: &rusqlite::Transaction<'_>,
) -> rusqlite::Result<()> {
    let rows: Vec<(i64, String, String)> = {
        let mut statement = transaction.prepare(
            "SELECT id, role, content FROM messages
             WHERE (role = 'user' AND content LIKE '<context>%')
                OR (role = 'user_blocks'
                    AND content LIKE '[{\"type\":\"text\",\"text\":\"<context>%')",
        )?;
        let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    for (id, role, content) in rows {
        let blocks = if role == "user" {
            match split_context_preamble(&content) {
                Some(blocks) => blocks,
                None => continue,
            }
        } else {
            let Ok(mut existing) = serde_json::from_str::<Vec<serde_json::Value>>(&content) else {
                continue;
            };
            let Some(split) = existing
                .first()
                .filter(|first| first["type"] == "text")
                .and_then(|first| first["text"].as_str())
                .and_then(split_context_preamble)
            else {
                continue;
            };
            existing.splice(0..1, split);
            existing
        };
        let encoded = match serde_json::to_string(&blocks) {
            Ok(encoded) => encoded,
            Err(error) => {
                return Err(rusqlite::Error::ToSqlConversionFailure(Box::new(error)));
            }
        };
        transaction.execute(
            "UPDATE messages SET role = 'user_blocks', content = ?1 WHERE id = ?2",
            rusqlite::params![encoded, id],
        )?;
    }
    Ok(())
}

/// A text that opens with the old inline preamble, as the two blocks it becomes, or `None` for a
/// text that does not.
fn split_context_preamble(text: &str) -> Option<Vec<serde_json::Value>> {
    const OPENING: &str = "<context>\n";
    const CLOSING: &str = "</context>";
    if !text.starts_with(OPENING) {
        return None;
    }
    let end = text.find(CLOSING)? + CLOSING.len();
    let context = &text[..end];
    let words = text[end..].trim_start_matches('\n');
    let mut blocks = vec![serde_json::json!({"type": "turn_context", "text": context})];
    if !words.is_empty() {
        blocks.push(serde_json::json!({"type": "text", "text": words}));
    }
    Some(blocks)
}

/// Image bytes move out of message rows into `blobs`, referenced by content hash.
///
/// Every `{"type":"base64","media_type":…,"data":…}` object in a row's JSON, wherever the envelope
/// puts it, becomes `{"type":"blob","hash":…,"media_type":…,"size":…}` and its bytes one row in
/// `blobs`, so the same screenshot read twice is stored once. `message_blobs` records which rows
/// reference which bytes, which is what the sweep after a session delete reads. A payload that is
/// not base64 stays where it is; a row already in the reference shape has nothing left to move.
fn images_live_in_blobs(transaction: &rusqlite::Transaction<'_>) -> rusqlite::Result<()> {
    transaction.execute_batch(
        "CREATE TABLE IF NOT EXISTS blobs (
             hash TEXT PRIMARY KEY,
             media_type TEXT NOT NULL,
             bytes BLOB NOT NULL,
             size INTEGER NOT NULL,
             created_at TEXT NOT NULL
         );
         CREATE TABLE IF NOT EXISTS message_blobs (
             message_id INTEGER NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
             hash TEXT NOT NULL REFERENCES blobs(hash),
             PRIMARY KEY (message_id, hash)
         );
         CREATE INDEX IF NOT EXISTS idx_message_blobs_hash ON message_blobs(hash);",
    )?;
    let rows: Vec<(i64, String)> = {
        let mut statement = transaction.prepare(
            "SELECT id, content FROM messages WHERE content LIKE '%\"type\":\"base64\"%'",
        )?;
        let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    let now = chrono::Utc::now().to_rfc3339();
    for (id, content) in rows {
        let Ok(mut value) = serde_json::from_str::<serde_json::Value>(&content) else {
            continue;
        };
        let mut blobs = Vec::new();
        if !move_inline_images(&mut value, &mut blobs) {
            continue;
        }
        for (hash, media_type, bytes) in &blobs {
            transaction.execute(
                "INSERT OR IGNORE INTO blobs (hash, media_type, bytes, size, created_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                rusqlite::params![hash, media_type, bytes, bytes.len() as i64, now],
            )?;
            transaction.execute(
                "INSERT OR IGNORE INTO message_blobs (message_id, hash) VALUES (?1, ?2)",
                rusqlite::params![id, hash],
            )?;
        }
        let encoded = match serde_json::to_string(&value) {
            Ok(encoded) => encoded,
            Err(error) => {
                return Err(rusqlite::Error::ToSqlConversionFailure(Box::new(error)));
            }
        };
        transaction.execute(
            "UPDATE messages SET content = ?1 WHERE id = ?2",
            rusqlite::params![encoded, id],
        )?;
    }
    Ok(())
}

/// Replace every inline image object under `value` with its reference, collecting the bytes.
/// Returns whether anything changed.
fn move_inline_images(
    value: &mut serde_json::Value,
    blobs: &mut Vec<(String, String, Vec<u8>)>,
) -> bool {
    use base64::Engine;
    use sha2::Digest;
    match value {
        serde_json::Value::Object(map) => {
            // Only the `source` of an image block. A tool call's arguments or a text block could
            // carry an object of the same shape, and those are the model's words, not an image
            // Meka stored: rewriting them would leave a reference no reader ever resolves.
            let is_image = map.get("type").and_then(|kind| kind.as_str()) == Some("image");
            let inline = is_image
                && map.get("source").is_some_and(|source| {
                    source.get("type").and_then(|kind| kind.as_str()) == Some("base64")
                        && source.get("data").is_some_and(|data| data.is_string())
                        && source
                            .get("media_type")
                            .is_some_and(|media| media.is_string())
                });
            if inline {
                let source = &map["source"];
                let data = source["data"].as_str().unwrap_or_default();
                let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(data.as_bytes())
                else {
                    return false;
                };
                let media_type = source["media_type"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string();
                let digest = sha2::Sha256::digest(&bytes);
                let mut hash = String::with_capacity(64);
                for byte in digest {
                    hash.push_str(&format!("{byte:02x}"));
                }
                let size = bytes.len();
                blobs.push((hash.clone(), media_type.clone(), bytes));
                map.insert(
                    "source".to_string(),
                    serde_json::json!({
                        "type": "blob",
                        "hash": hash,
                        "media_type": media_type,
                        "size": size,
                    }),
                );
                return true;
            }
            let mut changed = false;
            for child in map.values_mut() {
                changed |= move_inline_images(child, blobs);
            }
            changed
        }
        serde_json::Value::Array(items) => {
            let mut changed = false;
            for item in items {
                changed |= move_inline_images(item, blobs);
            }
            changed
        }
        _ => false,
    }
}

/// Three columns and four indexes take the names one rule gives them, and the JSON in two columns
/// takes the serde shapes the rest of Meka writes.
///
/// `gate_spec` holds JSON and takes the `_json` suffix its siblings carry; `claimed_until` names an
/// instant and takes `_at`; `memories.recorded_at` is the row's creation stamp and is `created_at`
/// like every other table's. An index is `idx_<table>_<columns>`. A thinking block's `opaque`
/// object is tagged `type` like every other tagged object in a message, and a gate's pointer test
/// is spelled `not_empty`, the one value in a stored gate spec that kebab-case and snake_case spell
/// differently.
///
/// Each rename is guarded on what is there and each JSON rewrite tests for the shape it converts
/// from, so a replay finds nothing to do. The frozen 0.43 step puts `gate_spec` and `claimed_until`
/// back, empty, on a replay; [`rename_column`] drops them again. The store a renumbered build left
/// never gained `gate_spec` at all, and has no gate to respell.
fn columns_follow_one_naming_rule(transaction: &rusqlite::Transaction<'_>) -> rusqlite::Result<()> {
    let has_gate_spec_json =
        rename_column(transaction, "scheduled_jobs", "gate_spec", "gate_spec_json")?;
    rename_column(
        transaction,
        "scheduled_jobs",
        "claimed_until",
        "claim_expires_at",
    )?;
    rename_column(transaction, "memories", "recorded_at", "created_at")?;
    transaction.execute_batch(
        "DROP INDEX IF EXISTS idx_sessions_parent;
         CREATE INDEX IF NOT EXISTS idx_sessions_parent_session_id ON sessions(parent_session_id);
         DROP INDEX IF EXISTS idx_scheduled_jobs_next_fire;
         CREATE INDEX IF NOT EXISTS idx_scheduled_jobs_next_fire_at ON scheduled_jobs(next_fire_at);
         DROP INDEX IF EXISTS idx_scheduled_jobs_session;
         CREATE INDEX IF NOT EXISTS idx_scheduled_jobs_session_id ON scheduled_jobs(session_id);
         DROP INDEX IF EXISTS memories_rank;
         CREATE INDEX IF NOT EXISTS idx_memories_rank ON memories(priority, created_at DESC);",
    )?;
    retag_opaque_reasoning(transaction)?;
    if has_gate_spec_json {
        respell_pointer_tests(transaction)?;
    }
    Ok(())
}

/// `ALTER TABLE … RENAME COLUMN`, guarded on the table's current columns so a replay finds nothing
/// to do. Reports whether the table has `to` afterwards, which is false only for a store that never
/// gained `from`.
///
/// Both names present means a frozen step added the old one back, empty, on a replay that had
/// dropped `user_version`, which is what the 0.43 step does to `gate_spec` and `claimed_until`. It
/// is dropped again so the store converges on the head shape instead of being refused on every
/// later start for carrying a column head does not have.
fn rename_column(
    transaction: &rusqlite::Transaction<'_>,
    table: &str,
    from: &str,
    to: &str,
) -> rusqlite::Result<bool> {
    let columns: Vec<String> = {
        let mut statement = transaction.prepare("SELECT name FROM pragma_table_info(?1)")?;
        let rows = statement.query_map([table], |row| row.get::<_, String>(0))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    let has = |column: &str| columns.iter().any(|existing| existing == column);
    match (has(from), has(to)) {
        (true, false) => {
            transaction
                .execute_batch(&format!("ALTER TABLE {table} RENAME COLUMN {from} TO {to}"))?;
            Ok(true)
        }
        (true, true) => {
            transaction.execute_batch(&format!("ALTER TABLE {table} DROP COLUMN {from}"))?;
            Ok(true)
        }
        (false, present) => Ok(present),
    }
}

/// A thinking block's `opaque` object, tagged `kind` until 0.46, is retagged `type`.
///
/// Only a top-level thinking block whose `opaque` carries a string `kind` and no `type` is
/// touched: a tool call's arguments are the model's words, whatever their shape. The tag keeps its
/// position, so a converted row is byte for byte what a 0.46 write produces.
fn retag_opaque_reasoning(transaction: &rusqlite::Transaction<'_>) -> rusqlite::Result<()> {
    let rows: Vec<(i64, String)> = {
        let mut statement = transaction
            .prepare("SELECT id, content FROM messages WHERE content LIKE '%\"opaque\"%'")?;
        let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    for (id, content) in rows {
        let Ok(mut blocks) = serde_json::from_str::<Vec<serde_json::Value>>(&content) else {
            continue;
        };
        let mut changed = false;
        for block in &mut blocks {
            if block.get("type").and_then(|kind| kind.as_str()) != Some("thinking") {
                continue;
            }
            let Some(opaque) = block
                .get_mut("opaque")
                .and_then(|opaque| opaque.as_object_mut())
            else {
                continue;
            };
            if opaque.contains_key("type") || !opaque.get("kind").is_some_and(|tag| tag.is_string())
            {
                continue;
            }
            let mut retagged = serde_json::Map::new();
            for (key, value) in opaque.iter() {
                let key = if key == "kind" { "type" } else { key.as_str() };
                retagged.insert(key.to_string(), value.clone());
            }
            *opaque = retagged;
            changed = true;
        }
        if !changed {
            continue;
        }
        let encoded = match serde_json::to_string(&blocks) {
            Ok(encoded) => encoded,
            Err(error) => {
                return Err(rusqlite::Error::ToSqlConversionFailure(Box::new(error)));
            }
        };
        transaction.execute(
            "UPDATE messages SET content = ?1 WHERE id = ?2",
            rusqlite::params![encoded, id],
        )?;
    }
    Ok(())
}

/// A gate's pointer test spelled `not-empty`, as kebab-case wrote it until 0.46, becomes
/// `not_empty`. Only `when.at.is` is read, so a command that happens to contain the word is left
/// alone.
fn respell_pointer_tests(transaction: &rusqlite::Transaction<'_>) -> rusqlite::Result<()> {
    let rows: Vec<(String, String)> = {
        let mut statement = transaction.prepare(
            "SELECT id, gate_spec_json FROM scheduled_jobs WHERE gate_spec_json LIKE '%not-empty%'",
        )?;
        let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    for (id, spec) in rows {
        let Ok(mut value) = serde_json::from_str::<serde_json::Value>(&spec) else {
            continue;
        };
        let Some(test) = value.pointer_mut("/when/at/is") else {
            continue;
        };
        if test.as_str() != Some("not-empty") {
            continue;
        }
        *test = serde_json::Value::String("not_empty".to_string());
        let encoded = match serde_json::to_string(&value) {
            Ok(encoded) => encoded,
            Err(error) => {
                return Err(rusqlite::Error::ToSqlConversionFailure(Box::new(error)));
            }
        };
        transaction.execute(
            "UPDATE scheduled_jobs SET gate_spec_json = ?2 WHERE id = ?1",
            rusqlite::params![id, encoded],
        )?;
    }
    Ok(())
}

/// A `repair` row's thinking blocks take the `type` tag [`retag_opaque_reasoning`] gave every other
/// row's.
///
/// That step read each row as a list of blocks and passed over what it could not read as one. A
/// `repair` row is not a list: it is an externally tagged event, `{"Repair":{"replaced_count":..,
/// "messages":[..]}}`, and the messages it carries keep the thinking blocks of the rounds they
/// replaced. Left tagged `kind`, the row no longer decodes, `load_events` drops it, and the
/// conversation replays the very messages the provider had rejected. A `compact_boundary` row's
/// summary is a user message Meka wrote and carries no thinking; a `redact` row carries no
/// messages at all.
///
/// The same rule one level down, restated rather than shared: the step that first applied it is
/// frozen, and a helper the two called would change its digest. Only a top-level thinking block
/// whose `opaque` carries a string `kind` and no `type` is touched, so a replay and a row already
/// in the new shape find nothing to do, and a tool call's arguments are the model's words whatever
/// their shape.
fn repair_rows_retag_their_thinking(
    transaction: &rusqlite::Transaction<'_>,
) -> rusqlite::Result<()> {
    let rows: Vec<(i64, String)> = {
        let mut statement = transaction
            .prepare("SELECT id, content FROM messages WHERE content LIKE '%\"opaque\"%'")?;
        let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    for (id, content) in rows {
        let Ok(mut event) = serde_json::from_str::<serde_json::Value>(&content) else {
            continue;
        };
        let Some(messages) = event
            .get_mut("Repair")
            .and_then(|repair| repair.get_mut("messages"))
            .and_then(|messages| messages.as_array_mut())
        else {
            continue;
        };
        let mut changed = false;
        for message in messages {
            let Some(blocks) = message
                .get_mut("content")
                .and_then(|content| content.as_array_mut())
            else {
                continue;
            };
            for block in blocks {
                changed |= retag_thinking_block(block);
            }
        }
        if !changed {
            continue;
        }
        let encoded = match serde_json::to_string(&event) {
            Ok(encoded) => encoded,
            Err(error) => {
                return Err(rusqlite::Error::ToSqlConversionFailure(Box::new(error)));
            }
        };
        transaction.execute(
            "UPDATE messages SET content = ?1 WHERE id = ?2",
            rusqlite::params![encoded, id],
        )?;
    }
    Ok(())
}

/// Retag one thinking block's `opaque` object from `kind` to `type`, keeping the tag's position so
/// the block is byte for byte what a 0.46 write produces. Reports whether anything changed.
fn retag_thinking_block(block: &mut serde_json::Value) -> bool {
    if block.get("type").and_then(|kind| kind.as_str()) != Some("thinking") {
        return false;
    }
    let Some(opaque) = block
        .get_mut("opaque")
        .and_then(|opaque| opaque.as_object_mut())
    else {
        return false;
    };
    if opaque.contains_key("type") || !opaque.get("kind").is_some_and(|tag| tag.is_string()) {
        return false;
    }
    let mut retagged = serde_json::Map::new();
    for (key, value) in opaque.iter() {
        let key = if key == "kind" { "type" } else { key.as_str() };
        retagged.insert(key.to_string(), value.clone());
    }
    *opaque = retagged;
    true
}

/// Give a `CompactBoundary` event the record 0.84 writes, where it has none, and report whether
/// anything was added. A boundary from before the record takes the commonest case, an automatic
/// compaction at the ceiling written by the checkpoint with no memories and the tail kept, since
/// nothing in the store says otherwise; a key already present is left alone, so a replay and a
/// row in the new shape find nothing to do. The event is the externally tagged value both the
/// store row and the archive hold.
fn record_compaction_0_84(event: &mut serde_json::Value) -> bool {
    let Some(boundary) = event
        .get_mut("CompactBoundary")
        .and_then(|boundary| boundary.as_object_mut())
    else {
        return false;
    };
    let mut changed = false;
    for (key, value) in [
        ("trigger", serde_json::Value::String("reactive".to_string())),
        (
            "source",
            serde_json::Value::String("checkpoint".to_string()),
        ),
        ("memories_written", serde_json::Value::Array(Vec::new())),
        ("kept_recent", serde_json::Value::Bool(true)),
    ] {
        if !boundary.contains_key(key) {
            boundary.insert(key.to_string(), value);
            changed = true;
        }
    }
    changed
}

/// Give a `CompactBoundary` event the checkpoint rounds 0.88 records, where it has none, and
/// report whether anything was added: an empty list, since a boundary written before recorded no
/// rounds. A boundary already carrying the key keeps it, so a replay and a row in the new shape
/// find nothing to do. The event is the externally tagged value both the store row and the
/// archive hold.
fn record_checkpoint_0_88(event: &mut serde_json::Value) -> bool {
    let Some(boundary) = event
        .get_mut("CompactBoundary")
        .and_then(|boundary| boundary.as_object_mut())
    else {
        return false;
    };
    if boundary.contains_key("checkpoint") {
        return false;
    }
    boundary.insert(
        "checkpoint".to_string(),
        serde_json::Value::Array(Vec::new()),
    );
    true
}

/// Every `compact_boundary` row takes the checkpoint 0.88 records; see
/// [`record_checkpoint_0_88`].
fn compact_boundaries_record_an_empty_checkpoint(
    transaction: &rusqlite::Transaction<'_>,
) -> rusqlite::Result<()> {
    let rows: Vec<(i64, String)> = {
        let mut statement = transaction
            .prepare("SELECT id, content FROM messages WHERE kind = 'compact_boundary'")?;
        let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    for (id, content) in rows {
        let Ok(mut event) = serde_json::from_str::<serde_json::Value>(&content) else {
            continue;
        };
        if !record_checkpoint_0_88(&mut event) {
            continue;
        }
        let encoded = match serde_json::to_string(&event) {
            Ok(encoded) => encoded,
            Err(error) => {
                return Err(rusqlite::Error::ToSqlConversionFailure(Box::new(error)));
            }
        };
        transaction.execute(
            "UPDATE messages SET content = ?1 WHERE id = ?2",
            rusqlite::params![encoded, id],
        )?;
    }
    Ok(())
}

/// Give a `CompactBoundary` event the summary as written 0.88 records, where it has none, and
/// report whether anything was added: the text of its message after the prefix compaction writes,
/// up to the first section compaction writes after the summary, and nothing for a message without
/// the prefix. A summary that itself held one of those headings is cut there, which is the most a
/// boundary written before says of it. A boundary already carrying the key keeps it. The event is
/// the externally tagged value both the store row and the archive hold.
fn record_written_summary_0_88(event: &mut serde_json::Value) -> bool {
    let Some(boundary) = event
        .get_mut("CompactBoundary")
        .and_then(|boundary| boundary.as_object_mut())
    else {
        return false;
    };
    if boundary.contains_key("written_summary") {
        return false;
    }
    let text = boundary
        .get("summary")
        .and_then(|message| message.get("content"))
        .and_then(serde_json::Value::as_array)
        .and_then(|blocks| {
            blocks
                .iter()
                .find(|block| block.get("type").and_then(serde_json::Value::as_str) == Some("text"))
        })
        .and_then(|block| block.get("text"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    let written = written_summary_0_88(text).to_string();
    boundary.insert("written_summary".to_string(), written.into());
    true
}

/// The summary in the text of a message 0.88's compaction wrote, by the prefix and the section
/// openings it writes, as they read then.
fn written_summary_0_88(text: &str) -> &str {
    let Some(rest) = text.strip_prefix("[Conversation summary from session compaction]") else {
        return "";
    };
    let rest = rest.trim_start_matches('\n');
    let end = [
        "[Messages received, as written, oldest first]",
        "[The request this turn is answering, as the user wrote it]",
        "[Checklist]",
        "[Post-compaction context]",
        "[Continue the work directly from the summary above.",
    ]
    .iter()
    .filter_map(|opening| rest.find(&format!("\n\n{opening}")))
    .min()
    .unwrap_or(rest.len());
    rest.get(..end).unwrap_or(rest).trim_end()
}

/// Every `compact_boundary` row takes the summary as written 0.88 records; see
/// [`record_written_summary_0_88`].
fn compact_boundaries_record_their_written_summary(
    transaction: &rusqlite::Transaction<'_>,
) -> rusqlite::Result<()> {
    let rows: Vec<(i64, String)> = {
        let mut statement = transaction
            .prepare("SELECT id, content FROM messages WHERE kind = 'compact_boundary'")?;
        let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    for (id, content) in rows {
        let Ok(mut event) = serde_json::from_str::<serde_json::Value>(&content) else {
            continue;
        };
        if !record_written_summary_0_88(&mut event) {
            continue;
        }
        let encoded = match serde_json::to_string(&event) {
            Ok(encoded) => encoded,
            Err(error) => {
                return Err(rusqlite::Error::ToSqlConversionFailure(Box::new(error)));
            }
        };
        transaction.execute(
            "UPDATE messages SET content = ?1 WHERE id = ?2",
            rusqlite::params![encoded, id],
        )?;
    }
    Ok(())
}

/// The column that records the level each turn ran under, and every turn written before it given
/// the level [`level_in_blocks_0_88`] reads from the first of its own user messages that names one,
/// else its session's, else `read`. A copy a compaction kept is not the turn's own: a compaction
/// that runs before a turn opens writes the turns it keeps under that turn, ahead of its opening.
/// Safe to replay: the column is added once, and only a turn with no level is given one.
fn turns_record_their_permission_level(
    transaction: &rusqlite::Transaction<'_>,
) -> rusqlite::Result<()> {
    if !table_has_column(transaction, "turns", "permission")? {
        transaction.execute_batch("ALTER TABLE turns ADD COLUMN permission TEXT")?;
    }
    let turns: Vec<(String, Option<String>)> = {
        let mut statement = transaction.prepare(
            "SELECT t.id, s.permission FROM turns t LEFT JOIN sessions s ON s.id = t.session_id
             WHERE t.permission IS NULL",
        )?;
        let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    if turns.is_empty() {
        return Ok(());
    }
    // One pass over the messages, oldest first, since nothing indexes `messages.turn_id` and a
    // lookup per turn reads the whole table once for each.
    let unleveled: std::collections::HashSet<&str> =
        turns.iter().map(|(turn, _)| turn.as_str()).collect();
    let mut told: std::collections::HashMap<String, &'static str> =
        std::collections::HashMap::new();
    {
        let mut statement = transaction.prepare(
            "SELECT turn_id, content FROM messages
             WHERE kind = 'user_blocks' AND turn_id IS NOT NULL AND copy_of IS NULL ORDER BY id",
        )?;
        let mut rows = statement.query([])?;
        while let Some(row) = rows.next()? {
            let turn: String = row.get(0)?;
            if !unleveled.contains(turn.as_str()) || told.contains_key(&turn) {
                continue;
            }
            let content: String = row.get(1)?;
            if let Some(level) = serde_json::from_str::<serde_json::Value>(&content)
                .ok()
                .and_then(|blocks| level_in_blocks_0_88(&blocks))
            {
                told.insert(turn, level);
            }
        }
    }
    let mut update = transaction.prepare("UPDATE turns SET permission = ?1 WHERE id = ?2")?;
    for (turn, session_level) in &turns {
        let level = told
            .get(turn)
            .copied()
            .or_else(|| {
                session_level
                    .as_deref()
                    .and_then(|level| LEVELS_0_88.iter().copied().find(|known| *known == level))
            })
            .unwrap_or("read");
        update.execute(rusqlite::params![level, turn])?;
    }
    Ok(())
}

/// Every permission level 0.88 names.
const LEVELS_0_88: [&str; 4] = ["none", "read", "workspace", "unrestricted"];

/// The level the `[Permission context]` 0.88 writes into a turn's context block names, `read` from
/// `Level: read.` on the line under the header.
fn level_in_turn_context_0_88(text: &str) -> Option<&'static str> {
    let after = text.split_once("[Permission context]\nLevel: ")?.1;
    let word = after.split(['.', '\n']).next()?;
    LEVELS_0_88.iter().copied().find(|level| *level == word)
}

/// The level the first context block among a user message's `blocks` names.
fn level_in_blocks_0_88(blocks: &serde_json::Value) -> Option<&'static str> {
    blocks
        .as_array()?
        .iter()
        .filter(|block| {
            block.get("type").and_then(serde_json::Value::as_str) == Some("turn_context")
        })
        .find_map(|block| block.get("text")?.as_str())
        .and_then(level_in_turn_context_0_88)
}

/// Every turn of an archive's sessions takes the level 0.88 records, as the store's step gives
/// it: the one the first of the turn's own user messages that names one told the model, else the
/// session's, else `read`. Runs after [`link_kept_copies_0_87`], which names the copies a
/// compaction kept, since those are not the turn's own.
fn record_turn_levels_0_88(document: &mut serde_json::Value) {
    let Some(sessions) = document
        .get_mut("sessions")
        .and_then(|sessions| sessions.as_array_mut())
    else {
        return;
    };
    for session in sessions {
        let session_level = session
            .get("permission")
            .and_then(serde_json::Value::as_str)
            .and_then(|level| LEVELS_0_88.iter().copied().find(|known| *known == level));
        let told: std::collections::HashMap<String, &'static str> = session
            .get("events")
            .and_then(serde_json::Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|event| {
                let turn = event.get("turn_id")?.as_str()?;
                if !event.get("copy_of").is_none_or(serde_json::Value::is_null) {
                    return None;
                }
                let message = event.get("event")?.get("Append")?;
                // A user message that holds no result, as the store's step reads the
                // `user_blocks` rows.
                if message.get("role")?.as_str()? != "user"
                    || message.get("content")?.as_array()?.iter().any(|block| {
                        block.get("type").and_then(serde_json::Value::as_str) == Some("tool_result")
                    })
                {
                    return None;
                }
                Some((
                    turn.to_string(),
                    level_in_blocks_0_88(message.get("content")?)?,
                ))
            })
            .rev()
            .collect();
        let Some(turns) = session
            .get_mut("turns")
            .and_then(|turns| turns.as_array_mut())
        else {
            continue;
        };
        for turn in turns {
            if turn.get("permission").is_some() {
                continue;
            }
            let level = turn
                .get("id")
                .and_then(serde_json::Value::as_str)
                .and_then(|id| told.get(id).copied())
                .or(session_level)
                .unwrap_or("read");
            if let Some(turn) = turn.as_object_mut() {
                turn.insert("permission".to_string(), level.into());
            }
        }
    }
}

/// Every `compact_boundary` row takes the record 0.84 writes; see [`record_compaction_0_84`].
fn compact_boundaries_record_their_compaction(
    transaction: &rusqlite::Transaction<'_>,
) -> rusqlite::Result<()> {
    let rows: Vec<(i64, String)> = {
        let mut statement = transaction
            .prepare("SELECT id, content FROM messages WHERE kind = 'compact_boundary'")?;
        let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    for (id, content) in rows {
        let Ok(mut event) = serde_json::from_str::<serde_json::Value>(&content) else {
            continue;
        };
        if !record_compaction_0_84(&mut event) {
            continue;
        }
        let encoded = match serde_json::to_string(&event) {
            Ok(encoded) => encoded,
            Err(error) => {
                return Err(rusqlite::Error::ToSqlConversionFailure(Box::new(error)));
            }
        };
        transaction.execute(
            "UPDATE messages SET content = ?1 WHERE id = ?2",
            rusqlite::params![encoded, id],
        )?;
    }
    Ok(())
}

/// Every stored call of the meta-tool that loads a deferred schema takes its 0.60 name.
///
/// A call lives in an assistant row's block list or inside a `repair` envelope's messages; the walk
/// is generic over both. A `compact_boundary` row's snapshot names the tools a session loaded,
/// never the meta-tool itself, so it is never selected.
fn tool_use_blocks_call_tool_load(transaction: &rusqlite::Transaction<'_>) -> rusqlite::Result<()> {
    let rows: Vec<(i64, String)> = {
        let mut statement = transaction
            .prepare("SELECT id, content FROM messages WHERE content LIKE '%\"load_tool\"%'")?;
        let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    for (id, content) in rows {
        let Ok(mut value) = serde_json::from_str::<serde_json::Value>(&content) else {
            continue;
        };
        if !rename_tool_use_names(&mut value, "load_tool", "tool_load") {
            continue;
        }
        let encoded = match serde_json::to_string(&value) {
            Ok(encoded) => encoded,
            Err(error) => {
                return Err(rusqlite::Error::ToSqlConversionFailure(Box::new(error)));
            }
        };
        transaction.execute(
            "UPDATE messages SET content = ?1 WHERE id = ?2",
            rusqlite::params![encoded, id],
        )?;
    }
    Ok(())
}

/// Rename every `tool_use` block under `value` whose `name` is `from` to `to`, at any depth, and
/// report whether anything changed. A block's `input` is not descended into: arguments that happen
/// to spell a block are the model's data, not a call.
///
/// Generic over the envelope on purpose. An assistant row is a list of blocks, a `repair` row nests
/// messages in an envelope, and a session archive nests events in sessions; one walk serves the
/// ledger step above and the archive decoder in `export.rs`, which is the one door outside this
/// module that converts an older shape.
pub(crate) fn rename_tool_use_names(value: &mut serde_json::Value, from: &str, to: &str) -> bool {
    match value {
        serde_json::Value::Object(object) => {
            let is_call = object.get("type").and_then(|kind| kind.as_str()) == Some("tool_use");
            let mut changed = false;
            if is_call && object.get("name").and_then(|name| name.as_str()) == Some(from) {
                object.insert(
                    "name".to_string(),
                    serde_json::Value::String(to.to_string()),
                );
                changed = true;
            }
            for (key, child) in object.iter_mut() {
                if is_call && key == "input" {
                    continue;
                }
                changed |= rename_tool_use_names(child, from, to);
            }
            changed
        }
        serde_json::Value::Array(items) => {
            let mut changed = false;
            for item in items {
                changed |= rename_tool_use_names(item, from, to);
            }
            changed
        }
        _ => false,
    }
}

/// Every 0.60 rename, old name to new, for the tools whose calls a store or an archive may hold.
/// `todo` is not here: its split is by argument shape, see [`todo_name_0_60`].
const RENAMES_0_60: &[(&str, &str)] = &[
    ("edit_file", "file_edit"),
    ("execute_command", "shell_execute"),
    ("fetch_url", "web_fetch"),
    ("find_files", "file_find"),
    ("load_tool", "tool_load"),
    ("read_file", "file_read"),
    ("render_image", "image_render"),
    ("search_contents", "file_search"),
    ("write_file", "file_write"),
];

/// The three tools `todo` became, sorted.
const TODO_NAMES_0_60: [&str; 3] = ["todo_edit", "todo_read", "todo_write"];

/// The 0.60 name of `name`, when 0.60 renamed it.
fn renamed_0_60(name: &str) -> Option<&'static str> {
    RENAMES_0_60
        .iter()
        .find(|(from, _)| *from == name)
        .map(|(_, to)| *to)
}

/// The 0.60 name of a `todo` call, by what it carried: a list to write, statuses to edit, or
/// nothing to read. A call carrying both keeps `todo_write`, with its `set` left in the input:
/// history is a record and is not replayed.
fn todo_name_0_60(input: Option<&serde_json::Value>) -> &'static str {
    let carries = |key: &str| {
        input
            .and_then(|input| input.get(key))
            .is_some_and(|value| !value.is_null())
    };
    if carries("items") {
        "todo_write"
    } else if carries("set") {
        "todo_edit"
    } else {
        "todo_read"
    }
}

/// Apply every 0.60 rename under `value`, at any depth, and report whether anything changed: a
/// `tool_use` block by its name (a `todo` call by its argument shape, its `input` otherwise left
/// alone), and every `denied_tools` list, in which `todo` becomes its three members.
///
/// One walk serves the ledger step and the archive door in `export.rs`, the two places an older
/// shape is converted.
fn rename_tools_0_60(value: &mut serde_json::Value) -> bool {
    match value {
        serde_json::Value::Object(object) => {
            let is_call = object.get("type").and_then(|kind| kind.as_str()) == Some("tool_use");
            let mut changed = false;
            if is_call {
                let renamed = match object.get("name").and_then(|name| name.as_str()) {
                    Some("todo") => Some(todo_name_0_60(object.get("input"))),
                    Some(name) => renamed_0_60(name),
                    None => None,
                };
                if let Some(to) = renamed {
                    object.insert(
                        "name".to_string(),
                        serde_json::Value::String(to.to_string()),
                    );
                    changed = true;
                }
            }
            if let Some(list) = object
                .get_mut("denied_tools")
                .and_then(|list| list.as_array_mut())
            {
                let mut renamed_list = Vec::with_capacity(list.len());
                let mut touched = false;
                for entry in list.iter() {
                    match entry.as_str() {
                        Some("todo") => {
                            renamed_list.extend(
                                TODO_NAMES_0_60
                                    .iter()
                                    .map(|name| serde_json::Value::String((*name).to_string())),
                            );
                            touched = true;
                        }
                        Some(name) => match renamed_0_60(name) {
                            Some(to) => {
                                renamed_list.push(serde_json::Value::String(to.to_string()));
                                touched = true;
                            }
                            None => renamed_list.push(entry.clone()),
                        },
                        None => renamed_list.push(entry.clone()),
                    }
                }
                if touched {
                    *list = renamed_list;
                    changed = true;
                }
            }
            for (key, child) in object.iter_mut() {
                if is_call && key == "input" {
                    continue;
                }
                changed |= rename_tools_0_60(child);
            }
            changed
        }
        serde_json::Value::Array(items) => {
            let mut changed = false;
            for item in items {
                changed |= rename_tools_0_60(item);
            }
            changed
        }
        _ => false,
    }
}

/// [`rename_tools_0_60`] over a sub-agent spec held as a JSON string, as the session row and the
/// archive both hold it. `None` when nothing changed or the string is not JSON.
fn rename_tools_0_60_in_spec(spec: &str) -> Option<String> {
    let mut value: serde_json::Value = serde_json::from_str(spec).ok()?;
    if !rename_tools_0_60(&mut value) {
        return None;
    }
    serde_json::to_string(&value).ok()
}

/// 0.76 names a session's working directory and its additional workspace directories on the row
/// as the wire and the spawn call name them, and every sub-agent spec takes the three scope
/// fields the spawn call has. The columns are renamed only while the old name is there and the
/// new one is not, and a spec without either old key is left alone, so a replay changes nothing.
/// One step for both, so the spec conversion reads the column by the name this step gives it and
/// never by the one it takes away.
fn sessions_name_their_working_directory(
    transaction: &rusqlite::Transaction<'_>,
) -> rusqlite::Result<()> {
    rename_column_once(transaction, "sessions", "cwd", "working_directory")?;
    rename_column_once(
        transaction,
        "sessions",
        "additional_roots_json",
        "additional_workspace_directories_json",
    )?;
    let specs: Vec<(String, Option<String>, String)> = {
        let mut statement = transaction.prepare(
            "SELECT id, working_directory, subagent_spec_json FROM sessions WHERE \
             subagent_spec_json IS NOT NULL",
        )?;
        let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    for (id, working_directory, spec) in specs {
        if let Some(converted) = scope_fields_0_76_in_spec(&spec, working_directory.as_deref()) {
            transaction.execute(
                "UPDATE sessions SET subagent_spec_json = ?1 WHERE id = ?2",
                rusqlite::params![converted, id],
            )?;
        }
    }
    Ok(())
}

/// Move a spec's `writable_roots` and `readable_roots` into 0.76's three scope fields, reporting
/// whether anything changed: the first writable root becomes `working_directory` and the rest
/// `additional_workspace_directories`; the readable roots become
/// `additional_readable_directories`, beside `working_directory` set to `working_directory`, the
/// row's, when the spec named no writable root, since a worker given only readable roots worked
/// where its parent did. A spec naming neither stays bare, and one naming readable roots on a row
/// that recorded no directory becomes bare too, since a list without a working directory is a
/// spec no door can read. A spec without either old key is left as it is.
fn scope_fields_0_76(spec: &mut serde_json::Value, working_directory: Option<&str>) -> bool {
    let Some(object) = spec.as_object_mut() else {
        return false;
    };
    let writable = object.remove("writable_roots");
    let readable = object.remove("readable_roots");
    if writable.is_none() && readable.is_none() {
        return false;
    }
    let mut writable: Vec<serde_json::Value> = writable
        .and_then(|value| value.as_array().cloned())
        .unwrap_or_default();
    let readable: Vec<serde_json::Value> = readable
        .and_then(|value| value.as_array().cloned())
        .unwrap_or_default();
    if !writable.is_empty() {
        let first = writable.remove(0);
        object.insert("working_directory".to_string(), first);
        if !writable.is_empty() {
            object.insert(
                "additional_workspace_directories".to_string(),
                serde_json::Value::Array(writable),
            );
        }
    } else if !readable.is_empty()
        && let Some(working_directory) = working_directory
    {
        object.insert(
            "working_directory".to_string(),
            serde_json::Value::String(working_directory.to_string()),
        );
    }
    if !readable.is_empty() && object.contains_key("working_directory") {
        object.insert(
            "additional_readable_directories".to_string(),
            serde_json::Value::Array(readable),
        );
    }
    true
}

/// Every sub-agent spec without a `network` takes `host`, the setting every worker held before
/// the field existed. A spec that has one is left alone, so a replay changes nothing.
fn subagent_specs_name_their_network(
    transaction: &rusqlite::Transaction<'_>,
) -> rusqlite::Result<()> {
    let specs: Vec<(String, String)> = {
        let mut statement = transaction.prepare(
            "SELECT id, subagent_spec_json FROM sessions WHERE subagent_spec_json IS NOT NULL",
        )?;
        let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    for (id, spec) in specs {
        if let Some(stamped) = network_0_76_in_spec(&spec) {
            transaction.execute(
                "UPDATE sessions SET subagent_spec_json = ?1 WHERE id = ?2",
                rusqlite::params![stamped, id],
            )?;
        }
    }
    Ok(())
}

/// Give a spec the `network` 0.76 records, `host`, where it has none, reporting whether it did.
fn network_0_76(spec: &mut serde_json::Value) -> bool {
    let Some(object) = spec.as_object_mut() else {
        return false;
    };
    if object.contains_key("network") {
        return false;
    }
    object.insert(
        "network".to_string(),
        serde_json::Value::String("host".to_string()),
    );
    true
}

/// [`network_0_76`] over a spec held as a JSON string. `None` when nothing changed or the string
/// is not JSON.
fn network_0_76_in_spec(spec: &str) -> Option<String> {
    let mut value: serde_json::Value = serde_json::from_str(spec).ok()?;
    if !network_0_76(&mut value) {
        return None;
    }
    serde_json::to_string(&value).ok()
}

/// Every sub-agent spec without `allowed_servers` or `allowed_tools` takes `null` for the one it
/// lacks, the wire's spelling of a side the spawn call left unrestricted, which is all a spawn
/// before the fields could state. A spec that has both is left alone, so a replay changes nothing.
fn subagent_specs_name_their_allow_lists(
    transaction: &rusqlite::Transaction<'_>,
) -> rusqlite::Result<()> {
    let specs: Vec<(String, String)> = {
        let mut statement = transaction.prepare(
            "SELECT id, subagent_spec_json FROM sessions WHERE subagent_spec_json IS NOT NULL",
        )?;
        let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    for (id, spec) in specs {
        if let Some(stamped) = allow_lists_0_76_in_spec(&spec) {
            transaction.execute(
                "UPDATE sessions SET subagent_spec_json = ?1 WHERE id = ?2",
                rusqlite::params![stamped, id],
            )?;
        }
    }
    Ok(())
}

/// Five columns on `memories`, each guarded on the column set for the reason the module docs
/// give. The two conversions run only while their column is being added: on a replay the column
/// is there, and a memory the user has since moved from `inline` to `index`, or verified, must
/// not snap back.
fn memories_carry_load_references_source_verification_and_expiry(
    transaction: &rusqlite::Transaction<'_>,
) -> rusqlite::Result<()> {
    if !table_has_column(transaction, "memories", "load")? {
        transaction.execute_batch(
            "ALTER TABLE memories ADD COLUMN load TEXT NOT NULL DEFAULT 'index';
             UPDATE memories SET load = 'inline' WHERE priority = 0;",
        )?;
    }
    // `reference_list`, not `references`: SQLite refuses the latter unquoted as a column name.
    if !table_has_column(transaction, "memories", "reference_list")? {
        transaction.execute_batch(
            "ALTER TABLE memories ADD COLUMN reference_list TEXT NOT NULL DEFAULT '[]'",
        )?;
    }
    if !table_has_column(transaction, "memories", "source")? {
        transaction
            .execute_batch("ALTER TABLE memories ADD COLUMN source TEXT NOT NULL DEFAULT ''")?;
    }
    if !table_has_column(transaction, "memories", "verified_at")? {
        transaction.execute_batch(
            "ALTER TABLE memories ADD COLUMN verified_at TEXT NOT NULL DEFAULT '';
             UPDATE memories SET verified_at = created_at;",
        )?;
    }
    if !table_has_column(transaction, "memories", "expires_at")? {
        transaction.execute_batch("ALTER TABLE memories ADD COLUMN expires_at TEXT")?;
    }
    Ok(())
}

/// `projects` holds the projects, `sessions` and `memories` record the one they are on, and a
/// memory's name is unique within its tier rather than across the store.
///
/// A session with no project and a memory in the global tier record the empty string, as
/// `sessions.profile` records no profile. The name constraint moves from `name` to `(project,
/// name)`, which SQLite cannot alter in place, so `memories` is rebuilt under its own name. Every
/// row is copied with its `id`, so the external-content FTS table keeps addressing the right
/// rowids, and the index is rebuilt anyway so the step leaves it whole on its own. The drop takes
/// the index's triggers with it; they come back on the open that follows, from
/// `crate::memory::reconcile_index`, which owns them and nothing else creates. The column
/// halves are guarded on `project` being absent and the table is created only where it is not,
/// so a replay over a store that lost its `user_version` finds nothing to do; the backfill gives
/// every name the rows carry a project row, dated by the oldest row on it, and ignores the names
/// that have one. No frozen step reads an object the rebuild removes: each names `memories`
/// itself, which keeps its name, so `classify_by_shape`'s floor stays where it is.
fn projects_are_rows_named_by_sessions_and_memories(
    transaction: &rusqlite::Transaction<'_>,
) -> rusqlite::Result<()> {
    if !table_has_column(transaction, "sessions", "project")? {
        transaction
            .execute_batch("ALTER TABLE sessions ADD COLUMN project TEXT NOT NULL DEFAULT ''")?;
    }
    if !table_has_column(transaction, "memories", "project")? {
        transaction.execute_batch(
            "CREATE TABLE memories_new (
                id             INTEGER PRIMARY KEY,
                name           TEXT NOT NULL COLLATE NOCASE,
                project        TEXT NOT NULL DEFAULT '',
                description    TEXT NOT NULL,
                tags           TEXT NOT NULL DEFAULT '',
                body           TEXT NOT NULL DEFAULT '',
                priority       INTEGER NOT NULL DEFAULT 5,
                created_at     TEXT NOT NULL,
                updated_at     TEXT NOT NULL,
                read_count     INTEGER NOT NULL DEFAULT 0,
                load           TEXT NOT NULL DEFAULT 'index',
                reference_list TEXT NOT NULL DEFAULT '[]',
                source         TEXT NOT NULL DEFAULT '',
                verified_at    TEXT NOT NULL DEFAULT '',
                expires_at     TEXT,
                UNIQUE (project, name)
             );
             INSERT INTO memories_new (id, name, description, tags, body, priority, created_at,
                                       updated_at, read_count, load, reference_list, source,
                                       verified_at, expires_at)
             SELECT id, name, description, tags, body, priority, created_at, updated_at,
                    read_count, load, reference_list, source, verified_at, expires_at
             FROM memories;
             DROP TABLE memories;
             ALTER TABLE memories_new RENAME TO memories;
             CREATE INDEX IF NOT EXISTS idx_memories_priority_created_at
                 ON memories(priority, created_at DESC);
             INSERT INTO memories_fts(memories_fts) VALUES('rebuild');",
        )?;
    }
    transaction.execute_batch(
        "CREATE TABLE IF NOT EXISTS projects (
            name       TEXT PRIMARY KEY NOT NULL,
            created_at TEXT NOT NULL
         );
         INSERT OR IGNORE INTO projects (name, created_at)
         SELECT project, MIN(created_at) FROM (
             SELECT project, created_at FROM sessions WHERE project != ''
             UNION ALL
             SELECT project, created_at FROM memories WHERE project != ''
         )
         GROUP BY project;",
    )?;
    Ok(())
}

/// Give a spec the two allow-list keys 0.76 records, `null` each, where it lacks them, reporting
/// whether it did.
fn allow_lists_0_76(spec: &mut serde_json::Value) -> bool {
    let Some(object) = spec.as_object_mut() else {
        return false;
    };
    let mut changed = false;
    for key in ["allowed_servers", "allowed_tools"] {
        if !object.contains_key(key) {
            object.insert(key.to_string(), serde_json::Value::Null);
            changed = true;
        }
    }
    changed
}

/// [`allow_lists_0_76`] over a spec held as a JSON string. `None` when nothing changed or the
/// string is not JSON.
fn allow_lists_0_76_in_spec(spec: &str) -> Option<String> {
    let mut value: serde_json::Value = serde_json::from_str(spec).ok()?;
    if !allow_lists_0_76(&mut value) {
        return None;
    }
    serde_json::to_string(&value).ok()
}

/// [`scope_fields_0_76`] over a sub-agent spec held as a JSON string, as the session row and the
/// archive both hold it. `None` when nothing changed or the string is not JSON.
fn scope_fields_0_76_in_spec(spec: &str, working_directory: Option<&str>) -> Option<String> {
    let mut value: serde_json::Value = serde_json::from_str(spec).ok()?;
    if !scope_fields_0_76(&mut value, working_directory) {
        return None;
    }
    serde_json::to_string(&value).ok()
}

/// Every session of an archive takes 0.76's names: `cwd` becomes `working_directory`,
/// `additional_roots` becomes `additional_workspace_directories`, and its spec takes the three
/// scope fields by [`scope_fields_0_76`], with the session's own directory as the row's, and the
/// `network` of [`network_0_76`]. A
/// session that already has a new name keeps its value and loses the old key: the conversions
/// before this one run again on every pass, and [`require_fields_0_65`] puts an empty
/// `additional_roots` back wherever the key is absent, which after this pass is everywhere.
fn name_working_directories_0_76(document: &mut serde_json::Value) {
    let Some(sessions) = document
        .get_mut("sessions")
        .and_then(|sessions| sessions.as_array_mut())
    else {
        return;
    };
    for session in sessions {
        let Some(fields) = session.as_object_mut() else {
            continue;
        };
        for (old, new) in [
            ("cwd", "working_directory"),
            ("additional_roots", "additional_workspace_directories"),
        ] {
            if let Some(value) = fields.remove(old)
                && !fields.contains_key(new)
            {
                fields.insert(new.to_string(), value);
            }
        }
        let working_directory = fields
            .get("working_directory")
            .and_then(|value| value.as_str())
            .map(str::to_string);
        let converted = fields
            .get("subagent_spec_json")
            .and_then(|spec| spec.as_str())
            .and_then(|spec| scope_fields_0_76_in_spec(spec, working_directory.as_deref()));
        if let Some(converted) = converted {
            fields.insert("subagent_spec_json".to_string(), converted.into());
        }
        let stamped = fields
            .get("subagent_spec_json")
            .and_then(|spec| spec.as_str())
            .and_then(network_0_76_in_spec);
        if let Some(stamped) = stamped {
            fields.insert("subagent_spec_json".to_string(), stamped.into());
        }
    }
}

/// Every session's spec takes the two allow-list keys of [`allow_lists_0_76`] where it lacks
/// them, as the ledger gives a store's.
fn name_allow_lists_0_76(document: &mut serde_json::Value) {
    let Some(sessions) = document
        .get_mut("sessions")
        .and_then(|sessions| sessions.as_array_mut())
    else {
        return;
    };
    for session in sessions {
        let Some(fields) = session.as_object_mut() else {
            continue;
        };
        let stamped = fields
            .get("subagent_spec_json")
            .and_then(|spec| spec.as_str())
            .and_then(allow_lists_0_76_in_spec);
        if let Some(stamped) = stamped {
            fields.insert("subagent_spec_json".to_string(), stamped.into());
        }
    }
}

/// The archive `format_version` 0.59 wrote.
const ARCHIVE_FORMAT_0_59: u64 = 3;
/// The archive `format_version` 0.60 through 0.64 wrote. Those releases added fields to the
/// session and the envelope without a bump, each defaulted at read, so an archive of this version
/// may lack any of them.
const ARCHIVE_FORMAT_0_64: u64 = 4;
/// The archive `format_version` 0.65 and 0.66 wrote, whose stats carry no turn position.
const ARCHIVE_FORMAT_0_66: u64 = 5;
/// The archive `format_version` 0.67 through 0.69 wrote, which carries no turns and names none on
/// its events.
const ARCHIVE_FORMAT_0_69: u64 = 6;
/// The archive `format_version` 0.70's development builds wrote, with turns but with the todo
/// tools' names and no checklist on its boundaries.
const ARCHIVE_FORMAT_0_70_DEVELOPMENT: u64 = 7;
/// The archive `format_version` 0.70's later development builds wrote, with the checklist but
/// with every nudge as plain text.
const ARCHIVE_FORMAT_0_70_DEVELOPMENT_2: u64 = 8;
/// The archive `format_version` 0.70 through 0.75 wrote, naming a session's `cwd` and
/// `additional_roots` and a spec's `writable_roots` and `readable_roots`.
const ARCHIVE_FORMAT_0_75: u64 = 9;
/// The archive `format_version` 0.76's development builds wrote, with an inbox item, a scheduled
/// job's fire and a background report as `text` blocks, or the report as a section of the
/// context block.
const ARCHIVE_FORMAT_0_76_DEVELOPMENT: u64 = 10;
/// The archive `format_version` 0.76 wrote, whose thinking blocks carry a Claude signature or
/// sealed Responses reasoning and never a Chat Completions endpoint's own text.
const ARCHIVE_FORMAT_0_76: u64 = 11;
/// The archive `format_version` 0.77 wrote, whose turns say nothing about why one was canceled.
const ARCHIVE_FORMAT_0_77: u64 = 12;
/// The archive `format_version` the 0.78 development line wrote, whose turns say nothing about a
/// fallback profile having served one.
const ARCHIVE_FORMAT_0_78_DEVELOPMENT: u64 = 13;
/// The archive `format_version` 0.78 wrote, whose sub-agent specs from before 0.76 name no
/// allow-lists.
const ARCHIVE_FORMAT_0_78: u64 = 14;
/// The archive `format_version` 0.79 through 0.83 wrote, whose boundaries record nothing about
/// their compaction.
const ARCHIVE_FORMAT_0_83: u64 = 15;
/// The archive `format_version` 0.84 and 0.85 wrote, whose events never record that Claude's
/// thinking stopped being sent.
const ARCHIVE_FORMAT_0_85: u64 = 16;
/// The archive `format_version` 0.86 wrote, whose sealed reasoning names no endpoint.
const ARCHIVE_FORMAT_0_86: u64 = 17;
/// The archive `format_version` 0.87 wrote, whose tool results record nothing a screen draws.
const ARCHIVE_FORMAT_0_87: u64 = 18;
/// The archive `format_version` 0.88's development builds wrote before its turns recorded the
/// permission level they ran under.
const ARCHIVE_FORMAT_0_88_DEVELOPMENT: u64 = 19;
/// The archive `format_version` 0.88's later development builds wrote, whose boundaries record
/// their summary only inside the message they carry.
const ARCHIVE_FORMAT_0_88_DEVELOPMENT_2: u64 = 20;
/// The archive `format_version` 0.88 wrote, in which a compaction run between turns is no turn: a
/// build that reads one draws it as the compaction alone, as it always was, so nothing converts.
const ARCHIVE_FORMAT_0_88: u64 = 21;
/// The archive `format_version` 0.89 and 0.90 wrote, whose background calls record their task
/// only in the words they were answered with.
const ARCHIVE_FORMAT_0_90: u64 = 22;
/// The archive `format_version` 0.91 wrote, which carries what Meka wrote into a conversation as
/// text: notes, a compaction's summary, unparsed arguments, captions, large outputs' references.
const ARCHIVE_FORMAT_0_91: u64 = 23;
/// The archive `format_version` 0.92's development builds wrote before replies were recorded as
/// returned: no reply carries a record, and an empty one carries Meka's sentence in its place.
const ARCHIVE_FORMAT_0_92_DEVELOPMENT: u64 = 24;
/// The archive `format_version` 0.92's later development builds wrote, whose sessions' counters
/// carry no tools the session called.
const ARCHIVE_FORMAT_0_92_DEVELOPMENT_2: u64 = 25;
/// The archive `format_version` 0.92 wrote, whose boundaries record no answer to whether a person
/// asked for a tail, as a boundary the store held then does after its ledger step, and count an
/// unanswered prompt kept alone as recent turns kept.
const ARCHIVE_FORMAT_0_92: u64 = 26;
/// The archive `format_version` 0.93 wrote, whose turns record no output cap too large; nothing
/// converts.
const ARCHIVE_FORMAT_0_93: u64 = 27;
/// The archive `format_version` 0.94 wrote, and 0.95's development builds before their turns
/// carried a refusal, which recorded a login that must be redone in the shell's sentence.
const ARCHIVE_FORMAT_0_94: u64 = 28;
/// The archive `format_version` 0.95's development builds wrote, whose `scheduled` blocks name
/// their schedule `job_id`.
const ARCHIVE_FORMAT_0_95_DEVELOPMENT: u64 = 29;
/// The archive `format_version` 0.95 and 0.96 wrote, whose failures record no account renamed or
/// removed while in use; nothing converts.
const ARCHIVE_FORMAT_0_96: u64 = 30;
/// The archive `format_version` 0.97's development builds wrote, whose sessions carry their
/// recorded answers and their sub-agent specs as the store held them then, a flag or a term
/// short where an older build wrote the row.
const ARCHIVE_FORMAT_0_97_DEVELOPMENT: u64 = 31;
/// The archive `format_version` 0.97 wrote, whose thinking blocks record no thought signature;
/// nothing converts.
const ARCHIVE_FORMAT_0_97: u64 = 32;
/// The archive `format_version` 0.98 and 0.99 wrote, whose stops record no explanation.
const ARCHIVE_FORMAT_0_99: u64 = 33;

/// How the text Meka wrote into a user message on another's behalf began before 0.76 typed it,
/// as 0.76's own renderers wrote it: the header above an inbox item with a named source and
/// without one, above a scheduled job's fire, and above a report of one task and of several.
/// Frozen here, since the renderers may move on and this step converts what they wrote then.
const INBOX_HEADER_0_76: &str = "[Message from ";
const UNNAMED_INBOX_HEADER_0_76: &str = "[Message arrived ";
const SCHEDULED_HEADER_0_76: &str = "[Scheduled job ";
const REPORT_HEADER_0_76: &str = "[Background task reporting at ";
const REPORTS_HEADER_0_76: &str = "[Background tasks (";
/// What a scheduled fire's text put between its header and the job's words, and before the
/// gate's output.
const SCHEDULED_WORDS_SEPARATOR_0_76: &str = "\n\n";
const GATE_OUTPUT_HEADER_0_76: &str = "\n\n[Gate output]\n";
/// The id a row names is resolved from the short one a text carried: the table and the prefix
/// in, the one full id that starts with it out, or `None` where the store holds none or several,
/// and always `None` for an archive, which has no rows to ask.
type IdResolver<'a> = dyn FnMut(&str, &str) -> Option<String> + 'a;

/// A `text` block of a user message as 0.76 types it, or `None` for words a person typed: an
/// inbox item by its header, with the source the header names and the words under it, and
/// neither the item's id nor its class, which the text never held; a scheduled job's fire by its
/// header, with the job's short id resolved where the store still has the job and its words
/// taken from between the header and the gate's output; a background report by its header, with
/// every task the bold markers name.
fn typed_block_0_76(text: &str, resolve: &mut IdResolver<'_>) -> Option<serde_json::Value> {
    if let Some(rest) = text.strip_prefix(INBOX_HEADER_0_76) {
        let (header, body) = rest.split_once("]\n")?;
        let source = header.split_once(", arrived ").map(|(source, _)| source)?;
        return Some(serde_json::json!({
            "type": "inbox",
            "source": source,
            "body": body,
            "text": text,
        }));
    }
    if let Some(rest) = text.strip_prefix(UNNAMED_INBOX_HEADER_0_76) {
        let (_, body) = rest.split_once("]\n")?;
        return Some(serde_json::json!({ "type": "inbox", "body": body, "text": text }));
    }
    if let Some(rest) = text.strip_prefix(SCHEDULED_HEADER_0_76) {
        let short_id = rest.split_once(' ').map(|(short_id, _)| short_id)?;
        let (_, after_header) = text.split_once(SCHEDULED_WORDS_SEPARATOR_0_76)?;
        let prompt = after_header
            .split_once(GATE_OUTPUT_HEADER_0_76)
            .map_or(after_header, |(prompt, _)| prompt);
        let job_id = resolve("scheduled_jobs", short_id).unwrap_or_else(|| short_id.to_string());
        return Some(serde_json::json!({
            "type": "scheduled",
            "job_id": job_id,
            "prompt": prompt,
            "text": text,
        }));
    }
    if text.starts_with(REPORT_HEADER_0_76) || text.starts_with(REPORTS_HEADER_0_76) {
        return Some(report_block_0_76(text, resolve));
    }
    None
}

/// A report's text as 0.76's block: the tasks named by the `**<short id>**` each task's line
/// opens with, resolved where the store still has the row.
fn report_block_0_76(text: &str, resolve: &mut IdResolver<'_>) -> serde_json::Value {
    let task_ids: Vec<String> = text
        .lines()
        .filter_map(|line| {
            let rest = line.strip_prefix("**")?;
            let (short_id, _) = rest.split_once("**")?;
            Some(resolve("background_tasks", short_id).unwrap_or_else(|| short_id.to_string()))
        })
        .collect();
    serde_json::json!({ "type": "background_report", "task_ids": task_ids, "text": text })
}

/// A context block's text without the report 0.76's development builds wrote as its last
/// section, and that report, or `None` for a context carrying none. The section begins at the
/// newline the context's sections were joined with and runs to the block's closing tag, so what
/// is left is the context as a turn without a report wrote it.
fn report_in_context_0_76(context: &str) -> Option<(String, String)> {
    let start = [REPORT_HEADER_0_76, REPORTS_HEADER_0_76]
        .iter()
        .filter_map(|header| context.find(&format!("\n{header}")))
        .min()?;
    let end = context.rfind("</context>")?;
    if end <= start {
        return None;
    }
    Some((
        format!("{}</context>", &context[..start]),
        context[start + 1..end].to_string(),
    ))
}

/// Give the blocks of a user message their 0.76 kinds, reporting whether any changed: a `text`
/// block Meka wrote on another's behalf becomes its own kind, and a context block carrying a
/// report has the report moved out behind it. A block already typed matches nothing, so a replay
/// changes nothing.
#[allow(
    clippy::indexing_slicing,
    reason = "a shipped step's text is frozen by the ledger digest; its indexes are bounded in place"
)]
fn type_user_blocks_0_76(
    blocks: &mut Vec<serde_json::Value>,
    resolve: &mut IdResolver<'_>,
) -> bool {
    let mut changed = false;
    let mut index = 0;
    while index < blocks.len() {
        let kind = blocks[index]
            .get("type")
            .and_then(|kind| kind.as_str())
            .map(str::to_string);
        let text = blocks[index]
            .get("text")
            .and_then(|text| text.as_str())
            .map(str::to_string);
        match (kind.as_deref(), text) {
            (Some("text"), Some(text)) => {
                if let Some(block) = typed_block_0_76(&text, resolve) {
                    blocks[index] = block;
                    changed = true;
                }
            }
            (Some("turn_context"), Some(text)) => {
                if let Some((context, report)) = report_in_context_0_76(&text) {
                    blocks[index] = serde_json::json!({ "type": "turn_context", "text": context });
                    blocks.insert(index + 1, report_block_0_76(&report, resolve));
                    changed = true;
                    index += 1;
                }
            }
            _ => {}
        }
        index += 1;
    }
    changed
}

/// [`type_user_blocks_0_76`] over an `Append` event's user message, as the archive holds one.
fn type_user_event_0_76(event: &mut serde_json::Value, resolve: &mut IdResolver<'_>) -> bool {
    let Some(message) = event
        .get_mut("Append")
        .and_then(|message| message.as_object_mut())
    else {
        return false;
    };
    if message.get("role").and_then(|role| role.as_str()) != Some("user") {
        return false;
    }
    let Some(blocks) = message
        .get_mut("content")
        .and_then(|content| content.as_array_mut())
    else {
        return false;
    };
    type_user_blocks_0_76(blocks, resolve)
}

/// [`type_user_event_0_76`] over every event of an archive, with no store to resolve a short id
/// against: a converted block names a task or a job by the short id the text carried.
fn type_user_events_0_76(document: &mut serde_json::Value) {
    let Some(sessions) = document
        .get_mut("sessions")
        .and_then(|sessions| sessions.as_array_mut())
    else {
        return;
    };
    let mut unresolved = |_: &str, _: &str| None;
    for session in sessions {
        if let Some(events) = session
            .get_mut("events")
            .and_then(|events| events.as_array_mut())
        {
            for event in events {
                if let Some(event) = event.get_mut("event") {
                    type_user_event_0_76(event, &mut unresolved);
                }
            }
        }
    }
}

/// Every user row holding text Meka wrote on another's behalf takes 0.76's blocks: a `user` row
/// that is such a text becomes a `user_blocks` row holding the one block, and a `user_blocks` or
/// `tool_results` row has each such `text` block typed and a report moved out of its context
/// block. A short id the text carried is resolved against the session's own rows where one row
/// starts with it.
fn inbox_items_fires_and_reports_are_blocks(
    transaction: &rusqlite::Transaction<'_>,
) -> rusqlite::Result<()> {
    let rows: Vec<(i64, String, String, String)> = {
        let mut statement = transaction.prepare(
            "SELECT id, session_id, kind, content FROM messages WHERE kind IN ('user', \
             'user_blocks', 'tool_results') AND (content LIKE ?1 OR content LIKE ?2 OR content \
             LIKE ?3 OR content LIKE ?4 OR content LIKE ?5)",
        )?;
        let rows = statement.query_map(
            rusqlite::params![
                format!("%{INBOX_HEADER_0_76}%"),
                format!("%{UNNAMED_INBOX_HEADER_0_76}%"),
                format!("%{SCHEDULED_HEADER_0_76}%"),
                format!("%{REPORT_HEADER_0_76}%"),
                format!("%{REPORTS_HEADER_0_76}%"),
            ],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    for (id, session_id, kind, content) in rows {
        let mut resolve = |table: &str, prefix: &str| -> Option<String> {
            let mut statement = transaction
                .prepare(&format!(
                    "SELECT id FROM {table} WHERE session_id = ?1 AND id LIKE ?2"
                ))
                .ok()?;
            let mut ids: Vec<String> = statement
                .query_map(rusqlite::params![session_id, format!("{prefix}%")], |row| {
                    row.get::<_, String>(0)
                })
                .ok()?
                .filter_map(|id| id.ok())
                .collect();
            (ids.len() == 1).then(|| ids.remove(0))
        };
        let encoded = if kind == "user" {
            let Some(block) = typed_block_0_76(&content, &mut resolve) else {
                continue;
            };
            serde_json::to_string(&serde_json::Value::Array(vec![block]))
        } else {
            let Ok(mut blocks) = serde_json::from_str::<Vec<serde_json::Value>>(&content) else {
                continue;
            };
            if !type_user_blocks_0_76(&mut blocks, &mut resolve) {
                continue;
            }
            serde_json::to_string(&blocks)
        };
        let encoded = match encoded {
            Ok(encoded) => encoded,
            Err(error) => {
                return Err(rusqlite::Error::ToSqlConversionFailure(Box::new(error)));
            }
        };
        transaction.execute(
            "UPDATE messages SET kind = 'user_blocks', content = ?1 WHERE id = ?2 AND kind = \
             'user'",
            rusqlite::params![encoded, id],
        )?;
        transaction.execute(
            "UPDATE messages SET content = ?1 WHERE id = ?2 AND kind != 'user'",
            rusqlite::params![encoded, id],
        )?;
    }
    Ok(())
}

/// The id a row names, resolved from the short one a text carried: the one row of `table` in
/// `session_id` whose id starts with `prefix`, or `None` where there is none or several.
fn resolve_id_0_76(
    transaction: &rusqlite::Transaction<'_>,
    session_id: &str,
    table: &str,
    prefix: &str,
) -> Option<String> {
    let mut statement = transaction
        .prepare(&format!(
            "SELECT id FROM {table} WHERE session_id = ?1 AND id LIKE ?2"
        ))
        .ok()?;
    let mut ids: Vec<String> = statement
        .query_map(rusqlite::params![session_id, format!("{prefix}%")], |row| {
            row.get::<_, String>(0)
        })
        .ok()?
        .filter_map(|id| id.ok())
        .collect();
    (ids.len() == 1).then(|| ids.remove(0))
}

/// The user messages an event holds, as an archive and a `repair` row hold one: an `Append`'s
/// one message, a `Repair`'s replacements for the messages it replaced; none for another event.
fn user_messages_0_76(event: &mut serde_json::Value) -> Vec<&mut serde_json::Value> {
    let messages: Vec<&mut serde_json::Value> = if event.get("Append").is_some() {
        event.get_mut("Append").into_iter().collect()
    } else {
        event
            .get_mut("Repair")
            .and_then(|repair| repair.get_mut("messages"))
            .and_then(|messages| messages.as_array_mut())
            .map(|messages| messages.iter_mut().collect())
            .unwrap_or_default()
    };
    messages
        .into_iter()
        .filter(|message| message.get("role").and_then(|role| role.as_str()) == Some("user"))
        .collect()
}

/// [`type_user_blocks_0_76`] over each user message a `Repair` event holds in place of the ones
/// it replaced, reporting whether any changed; an `Append` is [`type_user_event_0_76`]'s.
fn type_repair_event_0_76(event: &mut serde_json::Value, resolve: &mut IdResolver<'_>) -> bool {
    if event.get("Repair").is_none() {
        return false;
    }
    let mut changed = false;
    for message in user_messages_0_76(event) {
        if let Some(blocks) = message
            .get_mut("content")
            .and_then(|content| content.as_array_mut())
        {
            changed |= type_user_blocks_0_76(blocks, resolve);
        }
    }
    changed
}

/// The task ids a report's text names: the `**<short id>** (` each task's line opens with, eight
/// hex digits, which a bold line of a task's own output is not. An id the block holds for the
/// line is kept, since a live write names the row in full and the row may be swept since; a line
/// the block holds none for takes the store's row where it has one, the short id where not.
fn report_task_ids_0_76(text: &str, held: &[String], resolve: &mut IdResolver<'_>) -> Vec<String> {
    text.lines()
        .filter_map(|line| {
            let (short_id, _) = line.strip_prefix("**")?.split_once("** (")?;
            let is_short_id =
                short_id.len() == 8 && short_id.chars().all(|c| c.is_ascii_hexdigit());
            if !is_short_id {
                return None;
            }
            Some(
                held.iter()
                    .find(|id| id.starts_with(short_id))
                    .cloned()
                    .or_else(|| resolve("background_tasks", short_id))
                    .unwrap_or_else(|| short_id.to_string()),
            )
        })
        .collect()
}

/// Give every `background_report` block among `blocks` the task ids its text names, reporting
/// whether any changed.
fn name_report_tasks_0_76(blocks: &mut [serde_json::Value], resolve: &mut IdResolver<'_>) -> bool {
    let mut changed = false;
    for block in blocks.iter_mut() {
        if block.get("type").and_then(|kind| kind.as_str()) != Some("background_report") {
            continue;
        }
        let Some(text) = block
            .get("text")
            .and_then(|text| text.as_str())
            .map(str::to_string)
        else {
            continue;
        };
        let held: Vec<String> = block
            .get("task_ids")
            .and_then(|ids| ids.as_array())
            .map(|ids| {
                ids.iter()
                    .filter_map(|id| id.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        let task_ids = serde_json::Value::from(report_task_ids_0_76(&text, &held, resolve));
        if block.get("task_ids") != Some(&task_ids) {
            block["task_ids"] = task_ids;
            changed = true;
        }
    }
    changed
}

/// [`name_report_tasks_0_76`] over each user message an event holds.
fn name_report_tasks_in_event_0_76(
    event: &mut serde_json::Value,
    resolve: &mut IdResolver<'_>,
) -> bool {
    let mut changed = false;
    for message in user_messages_0_76(event) {
        if let Some(blocks) = message
            .get_mut("content")
            .and_then(|content| content.as_array_mut())
        {
            changed |= name_report_tasks_0_76(blocks, resolve);
        }
    }
    changed
}

/// [`type_repair_event_0_76`] and [`name_report_tasks_in_event_0_76`] over every event of an
/// archive, with no store to resolve a short id against.
fn type_repairs_and_name_report_tasks_0_76(document: &mut serde_json::Value) {
    let Some(sessions) = document
        .get_mut("sessions")
        .and_then(|sessions| sessions.as_array_mut())
    else {
        return;
    };
    let mut unresolved = |_: &str, _: &str| None;
    for session in sessions {
        if let Some(events) = session
            .get_mut("events")
            .and_then(|events| events.as_array_mut())
        {
            for event in events {
                if let Some(event) = event.get_mut("event") {
                    type_repair_event_0_76(event, &mut unresolved);
                    name_report_tasks_in_event_0_76(event, &mut unresolved);
                }
            }
        }
    }
}

/// Every `repair` row holding text Meka wrote on another's behalf takes 0.76's blocks in the
/// messages it holds in place of the ones it replaced, as those rows took them: the view a
/// replay reads is the repair's, so a block typed in the row it superseded and not in the repair
/// would still be shown as words a person typed.
fn repairs_take_the_relayed_blocks(
    transaction: &rusqlite::Transaction<'_>,
) -> rusqlite::Result<()> {
    let rows: Vec<(i64, String, String)> = {
        let mut statement = transaction.prepare(
            "SELECT id, session_id, content FROM messages WHERE kind = 'repair' AND (content \
             LIKE ?1 OR content LIKE ?2 OR content LIKE ?3 OR content LIKE ?4 OR content LIKE \
             ?5)",
        )?;
        let rows = statement.query_map(
            rusqlite::params![
                format!("%{INBOX_HEADER_0_76}%"),
                format!("%{UNNAMED_INBOX_HEADER_0_76}%"),
                format!("%{SCHEDULED_HEADER_0_76}%"),
                format!("%{REPORT_HEADER_0_76}%"),
                format!("%{REPORTS_HEADER_0_76}%"),
            ],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    for (id, session_id, content) in rows {
        let Ok(mut event) = serde_json::from_str::<serde_json::Value>(&content) else {
            continue;
        };
        let mut resolve = |table: &str, prefix: &str| -> Option<String> {
            resolve_id_0_76(transaction, &session_id, table, prefix)
        };
        if !type_repair_event_0_76(&mut event, &mut resolve) {
            continue;
        }
        let encoded = serde_json::to_string(&event)
            .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
        transaction.execute(
            "UPDATE messages SET content = ?1 WHERE id = ?2",
            rusqlite::params![encoded, id],
        )?;
    }
    Ok(())
}

/// Every `background_report` block names the tasks its text names and nothing else, in a
/// `user_blocks` and a `tool_results` row and in the messages a `repair` row holds: the ids are
/// read from the `**<short id>** (` each task's line opens with, so a bold line of a task's own
/// output names no task.
fn background_reports_name_only_their_tasks(
    transaction: &rusqlite::Transaction<'_>,
) -> rusqlite::Result<()> {
    let rows: Vec<(i64, String, String, String)> = {
        let mut statement = transaction.prepare(
            "SELECT id, session_id, kind, content FROM messages WHERE kind IN ('user_blocks', \
             'tool_results', 'repair') AND content LIKE '%background_report%'",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    for (id, session_id, kind, content) in rows {
        let Ok(mut value) = serde_json::from_str::<serde_json::Value>(&content) else {
            continue;
        };
        let mut resolve = |table: &str, prefix: &str| -> Option<String> {
            resolve_id_0_76(transaction, &session_id, table, prefix)
        };
        let changed = if kind == "repair" {
            name_report_tasks_in_event_0_76(&mut value, &mut resolve)
        } else {
            value
                .as_array_mut()
                .is_some_and(|blocks| name_report_tasks_0_76(blocks, &mut resolve))
        };
        if !changed {
            continue;
        }
        let encoded = serde_json::to_string(&value)
            .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
        transaction.execute(
            "UPDATE messages SET content = ?1 WHERE id = ?2",
            rusqlite::params![encoded, id],
        )?;
    }
    Ok(())
}

/// Bring the frontmatter of a memory export file written at format `from` to `current`, the
/// version this build writes, reporting whether `from` is one this build reads. An export is not
/// the store, so the ledger never reaches it; this is the export's one conversion, and the
/// versions it converts live here and nowhere else. The format has had one version, so there is
/// nothing to rewrite yet: `frontmatter` is what the first conversion will edit.
pub fn bring_memory_file_forward(
    _frontmatter: &mut yaml_serde::Value,
    from: u32,
    current: u32,
) -> bool {
    from == current
}

/// Bring a session archive written by an older Meka to the current shape, reporting whether it
/// was one. `current` is the version this build writes, handed in as data the way a [`Context`]
/// is. An archive is not the store, so the ledger never reaches it; this is the archive's one
/// conversion, and the numbers of the versions it converts live here and nowhere else.
///
/// 0.59's archive differs from 0.64's only in the tool names 0.60 changed: the events are walked
/// by [`rename_tools_0_60`], and each session's spec on its own, since it rides the archive as a
/// string. Both then take the fields 0.65 requires, by [`require_fields_0_65`], every version
/// before 0.67 takes the turn position 0.67 records, by [`number_turns_0_67`], and every version
/// before 0.70 takes the turns 0.70 records, none, by [`record_turns_0_70`]. Every version before
/// the release of 0.70 then takes the checklist tools' names, by [`rename_tools_0_70`], an empty
/// checklist on each boundary, by [`snapshot_checklists_0_70`], and the nudge's own block where a
/// nudge was written as text, by [`block_nudges_0_70`]. Every version before 0.76 then takes
/// 0.76's names for a session's directories and a spec's scope, by
/// [`name_working_directories_0_76`], and every version before the release of 0.76 the blocks
/// 0.76 gives an inbox item, a scheduled fire and a background report, by
/// [`type_user_events_0_76`], in a repair's messages too and with a report naming only its
/// tasks, by [`type_repairs_and_name_report_tasks_0_76`]. Every version before 0.79 then gives a
/// spec from before 0.76 the two allow-list keys it lacks, by [`name_allow_lists_0_76`]. Every
/// version then takes the record 0.84 writes on a compaction's boundary, by
/// [`record_compactions_0_84`], with the checkpoint and the written summary 0.88 adds to it, by
/// [`record_checkpoints_0_88`] and [`record_written_summaries_0_88`]; no origin for its sealed
/// reasoning, by [`name_sealed_origin_0_87`]; the links 0.87 gives the copies a compaction kept, by
/// [`link_kept_copies_0_87`]; and the level 0.88 records on each turn, by
/// [`record_turn_levels_0_88`], which reads those links. The three that recognize an old shape by
/// a text block's opening words are gated on the format, since in a later archive those words
/// can only be a person's. Every version last names each key 0.97 reads it with, by
/// [`name_every_key_in_archive_0_97`], each flag of its sessions' answers and each term of their
/// specs, by [`name_every_flag_in_archive_0_97`] and [`name_every_term_in_archive_0_97`], and
/// each redacted image's `item`, by [`name_redacted_items_in_archive_0_97`], and gives each stop
/// the explanation 0.100 records, by [`explain_stops_in_archive_0_100`]. The profile of a
/// session that names none is the importing installation's to give, by [`archive_profile_0_65`].
pub(crate) fn bring_archive_forward(document: &mut serde_json::Value, current: u64) -> bool {
    let from = document
        .get("format_version")
        .and_then(|version| version.as_u64());
    match from {
        Some(ARCHIVE_FORMAT_0_59) => {
            rename_tools_0_60(document);
            if let Some(sessions) = document
                .get_mut("sessions")
                .and_then(|sessions| sessions.as_array_mut())
            {
                for session in sessions {
                    let renamed = session
                        .get("subagent_spec_json")
                        .and_then(|spec| spec.as_str())
                        .and_then(rename_tools_0_60_in_spec);
                    if let Some(renamed) = renamed {
                        session["subagent_spec_json"] = renamed.into();
                    }
                }
            }
        }
        Some(ARCHIVE_FORMAT_0_64)
        | Some(ARCHIVE_FORMAT_0_66)
        | Some(ARCHIVE_FORMAT_0_69)
        | Some(ARCHIVE_FORMAT_0_70_DEVELOPMENT)
        | Some(ARCHIVE_FORMAT_0_70_DEVELOPMENT_2)
        | Some(ARCHIVE_FORMAT_0_75)
        | Some(ARCHIVE_FORMAT_0_76_DEVELOPMENT)
        | Some(ARCHIVE_FORMAT_0_76)
        | Some(ARCHIVE_FORMAT_0_77)
        | Some(ARCHIVE_FORMAT_0_78_DEVELOPMENT)
        | Some(ARCHIVE_FORMAT_0_78)
        | Some(ARCHIVE_FORMAT_0_83)
        | Some(ARCHIVE_FORMAT_0_85)
        | Some(ARCHIVE_FORMAT_0_86)
        | Some(ARCHIVE_FORMAT_0_87)
        | Some(ARCHIVE_FORMAT_0_88_DEVELOPMENT)
        | Some(ARCHIVE_FORMAT_0_88_DEVELOPMENT_2)
        | Some(ARCHIVE_FORMAT_0_88)
        | Some(ARCHIVE_FORMAT_0_90)
        | Some(ARCHIVE_FORMAT_0_91)
        | Some(ARCHIVE_FORMAT_0_92_DEVELOPMENT)
        | Some(ARCHIVE_FORMAT_0_92_DEVELOPMENT_2)
        | Some(ARCHIVE_FORMAT_0_92)
        | Some(ARCHIVE_FORMAT_0_93)
        | Some(ARCHIVE_FORMAT_0_94)
        | Some(ARCHIVE_FORMAT_0_95_DEVELOPMENT)
        | Some(ARCHIVE_FORMAT_0_96)
        | Some(ARCHIVE_FORMAT_0_97_DEVELOPMENT)
        | Some(ARCHIVE_FORMAT_0_97)
        | Some(ARCHIVE_FORMAT_0_99) => {}
        _ => return false,
    }
    require_fields_0_65(document);
    number_turns_0_67(document);
    record_turns_0_70(document);
    rename_tools_0_70(document);
    if let Some(sessions) = document
        .get_mut("sessions")
        .and_then(|sessions| sessions.as_array_mut())
    {
        for session in sessions {
            let renamed = session
                .get("subagent_spec_json")
                .and_then(|spec| spec.as_str())
                .and_then(rename_tools_0_70_in_spec);
            if let Some(renamed) = renamed {
                session["subagent_spec_json"] = renamed.into();
            }
        }
    }
    snapshot_checklists_0_70(document);
    // The conversions that recognize an old shape by a text block's opening words run only on the
    // formats that held it: in a later archive the same words are a person's, or a bridge's.
    let from = from.unwrap_or(current);
    if from < ARCHIVE_FORMAT_0_75 {
        block_nudges_0_70(document);
    }
    name_working_directories_0_76(document);
    name_allow_lists_0_76(document);
    if from < ARCHIVE_FORMAT_0_76 {
        type_user_events_0_76(document);
        type_repairs_and_name_report_tasks_0_76(document);
    }
    record_compactions_0_84(document);
    record_checkpoints_0_88(document);
    record_written_summaries_0_88(document);
    // Where an archive's reasoning was sealed is not something the archive says, so none is named
    // and the block is sent nowhere.
    name_sealed_origin_0_87(document, &serde_json::Value::Null);
    link_kept_copies_0_87(document);
    say_where_kept_copies_were_said_0_89(document);
    record_turn_levels_0_88(document);
    if from <= ARCHIVE_FORMAT_0_90 {
        record_background_starts_in_archive_0_90(document);
    }
    if from <= ARCHIVE_FORMAT_0_91 {
        type_content_in_archive_0_91(document);
    }
    if from <= ARCHIVE_FORMAT_0_92_DEVELOPMENT {
        record_replies_in_archive_0_91(document);
    }
    if from <= ARCHIVE_FORMAT_0_92_DEVELOPMENT_2 {
        record_tools_used_in_archive_0_92(document);
    }
    if from <= ARCHIVE_FORMAT_0_92 {
        count_lone_prompts_in_archive_0_93(document);
    }
    if from <= ARCHIVE_FORMAT_0_94 {
        type_spent_logins_in_archive_0_95(document);
    }
    if from <= ARCHIVE_FORMAT_0_95_DEVELOPMENT {
        name_schedule_ids_in_archive_0_95(document);
    }
    name_every_key_in_archive_0_97(document);
    name_every_flag_in_archive_0_97(document);
    name_every_term_in_archive_0_97(document);
    name_redacted_items_in_archive_0_97(document);
    explain_stops_in_archive_0_100(document);
    document["format_version"] = current.into();
    true
}

/// The keys 0.97 reads an archive's session with, which the exporter writes `null` when there is
/// nothing to say: an archive written before one of them existed names it nowhere, and the 0.96
/// reader read the absence as `null`.
const SESSION_KEYS_0_97: [&str; 5] = [
    "parent_id",
    "working_directory",
    "permission",
    "capabilities_json",
    "subagent_spec_json",
];

/// The keys 0.97 reads an archive's turn with, as [`SESSION_KEYS_0_97`] are a session's. A turn
/// 0.77 wrote names no `cancel_reason`, one 0.78's development builds wrote no `profile` and one
/// before 0.95 no `refusal`.
const TURN_KEYS_0_97: [&str; 8] = [
    "ended_at",
    "status",
    "stop_reason",
    "error_type",
    "detail",
    "refusal",
    "cancel_reason",
    "profile",
];

/// The keys 0.97 reads an archive's event with, as [`SESSION_KEYS_0_97`] are a session's.
const EVENT_KEYS_0_97: [&str; 2] = ["turn_id", "copy_of"];

/// Every session, turn and event of an archive names each key 0.97 reads it with, `null` where it
/// names none, the value the 0.96 reader gave the absence. A key it names is left as it is, so a
/// second pass changes nothing.
fn name_every_key_in_archive_0_97(document: &mut serde_json::Value) {
    fn name_each(object: &mut serde_json::Value, keys: &[&str]) {
        if let Some(fields) = object.as_object_mut() {
            for key in keys {
                fields.entry(*key).or_insert(serde_json::Value::Null);
            }
        }
    }
    let Some(sessions) = document
        .get_mut("sessions")
        .and_then(|sessions| sessions.as_array_mut())
    else {
        return;
    };
    for session in sessions {
        name_each(session, &SESSION_KEYS_0_97);
        for (list, keys) in [
            ("turns", &TURN_KEYS_0_97[..]),
            ("events", &EVENT_KEYS_0_97[..]),
        ] {
            if let Some(items) = session.get_mut(list).and_then(|items| items.as_array_mut()) {
                for item in items {
                    name_each(item, keys);
                }
            }
        }
    }
}

/// Every session of an archive whose recorded answers lack a flag takes it, by
/// [`answers_0_97_in_json`], as the ledger gives a store's.
fn name_every_flag_in_archive_0_97(document: &mut serde_json::Value) {
    let Some(sessions) = document
        .get_mut("sessions")
        .and_then(|sessions| sessions.as_array_mut())
    else {
        return;
    };
    for session in sessions {
        let whole = session
            .get("capabilities_json")
            .and_then(|answers| answers.as_str())
            .and_then(answers_0_97_in_json);
        if let Some(whole) = whole {
            session["capabilities_json"] = whole.into();
        }
    }
}

/// Every sub-agent's spec in an archive takes the terms it lacks, by [`spec_terms_0_97_in_spec`],
/// as the ledger gives a store's.
fn name_every_term_in_archive_0_97(document: &mut serde_json::Value) {
    let Some(sessions) = document
        .get_mut("sessions")
        .and_then(|sessions| sessions.as_array_mut())
    else {
        return;
    };
    for session in sessions {
        let whole = session
            .get("subagent_spec_json")
            .and_then(|spec| spec.as_str())
            .and_then(spec_terms_0_97_in_spec);
        if let Some(whole) = whole {
            session["subagent_spec_json"] = whole.into();
        }
    }
}

/// Every redaction among an archive's events names each image's `item`, by
/// [`redacted_items_0_97`], as the ledger gives a store's.
fn name_redacted_items_in_archive_0_97(document: &mut serde_json::Value) {
    let Some(sessions) = document
        .get_mut("sessions")
        .and_then(|sessions| sessions.as_array_mut())
    else {
        return;
    };
    for session in sessions {
        let Some(events) = session
            .get_mut("events")
            .and_then(|events| events.as_array_mut())
        else {
            continue;
        };
        for event in events {
            if let Some(inner) = event.get_mut("event") {
                redacted_items_0_97(inner);
            }
        }
    }
}

/// Every reply among an archive's events takes its stop's explanation, and its stop's details the
/// `finishMessage` its message carried, by [`explain_stop_0_100`], as the ledger gives a store's:
/// a reply's own event, and each round a compaction's record keeps.
fn explain_stops_in_archive_0_100(document: &mut serde_json::Value) {
    let Some(sessions) = document
        .get_mut("sessions")
        .and_then(|sessions| sessions.as_array_mut())
    else {
        return;
    };
    for session in sessions {
        let Some(events) = session
            .get_mut("events")
            .and_then(|events| events.as_array_mut())
        else {
            continue;
        };
        for event in events {
            let Some(event) = event.as_object_mut() else {
                continue;
            };
            if let Some(inner) = event.get_mut("event") {
                explain_rounds_0_100(inner);
            }
            // A copy, so the record and the message, two fields of one event, are held at once.
            let Some(mut reply) = event.get("reply").filter(|reply| !reply.is_null()).cloned()
            else {
                continue;
            };
            let message = event
                .get_mut("event")
                .and_then(|inner| inner.get_mut("Append"))
                .and_then(serde_json::Value::as_object_mut);
            let changed = match message {
                Some(message) => {
                    let changed =
                        explain_stop_0_100(&mut reply, message.get_mut("provider_fields"));
                    // A message whose last field the stop took has none of its own, which an
                    // archive leaves out.
                    if message
                        .get("provider_fields")
                        .and_then(serde_json::Value::as_object)
                        .is_some_and(serde_json::Map::is_empty)
                    {
                        message.shift_remove("provider_fields");
                    }
                    changed
                }
                None => explain_stop_0_100(&mut reply, None),
            };
            if changed {
                event.insert("reply".to_string(), reply);
            }
        }
    }
}

/// The profile an imported session runs on when `--profile` chose none, for an archive brought
/// forward from format `from`, `None` for one at this build's version. An archive of 0.59 through
/// 0.64, whose releases added the profile without a bump, that names none adopts `default`, the
/// importing installation's, which is all that can be known about it; [`require_fields_0_65`] gave
/// it the empty name. Any other names what it recorded, the empty name included, which no
/// installation configures.
pub(crate) fn archive_profile_0_65(
    from: Option<u64>,
    recorded: &str,
    default: Option<&str>,
) -> String {
    match (from, default) {
        (Some(from), Some(default)) if from < ARCHIVE_FORMAT_0_66 && recorded.is_empty() => {
            default.to_string()
        }
        _ => recorded.to_string(),
    }
}

/// Each turn and failed compaction in an archive from before 0.95 that holds
/// [`SPENT_LOGIN_SENTENCE_0_95_DEVELOPMENT`] takes the refusal it names, as a row the store held
/// then does after its ledger step.
fn type_spent_logins_in_archive_0_95(document: &mut serde_json::Value) {
    let Some(sessions) = document
        .get_mut("sessions")
        .and_then(|sessions| sessions.as_array_mut())
    else {
        return;
    };
    for session in sessions {
        if let Some(turns) = session
            .get_mut("turns")
            .and_then(|turns| turns.as_array_mut())
        {
            for turn in turns
                .iter_mut()
                .filter_map(serde_json::Value::as_object_mut)
            {
                let Some(refusal) = turn
                    .get("detail")
                    .and_then(serde_json::Value::as_str)
                    .and_then(spent_login_account_0_95)
                    .map(spent_login_refusal_0_95)
                else {
                    continue;
                };
                turn.insert("detail".to_string(), serde_json::Value::Null);
                turn.insert("refusal".to_string(), refusal);
            }
        }
        if let Some(events) = session
            .get_mut("events")
            .and_then(|events| events.as_array_mut())
        {
            for event in events {
                if let Some(inner) = event.get_mut("event") {
                    type_spent_login_0_95(inner);
                }
            }
        }
    }
}

/// Each boundary in an archive from before 0.93 whose compaction kept an unanswered prompt alone
/// says it kept no recent turns, as a row the store held then does after its ledger step.
fn count_lone_prompts_in_archive_0_93(document: &mut serde_json::Value) {
    let Some(sessions) = document
        .get_mut("sessions")
        .and_then(|sessions| sessions.as_array_mut())
    else {
        return;
    };
    for session in sessions {
        let Some(events) = session
            .get_mut("events")
            .and_then(|events| events.as_array_mut())
        else {
            continue;
        };
        let facts: Vec<RowFacts093<'_>> = events
            .iter()
            .map(|event| {
                let inner = event.get("event");
                let given = |key: &str| event.get(key).is_some_and(|value| !value.is_null());
                let prompt = inner
                    .and_then(|inner| inner.get("Append"))
                    .filter(|message| {
                        message.get("role").and_then(serde_json::Value::as_str) == Some("user")
                    })
                    .and_then(|message| message.get("content"))
                    .and_then(serde_json::Value::as_array)
                    .is_some_and(|blocks| {
                        !blocks.iter().any(|block| {
                            block.get("type").and_then(serde_json::Value::as_str)
                                == Some("tool_result")
                        })
                    });
                (
                    inner
                        .and_then(|inner| inner.get("CompactBoundary"))
                        .is_some(),
                    given("copy_of") || given("said_at"),
                    prompt,
                    event
                        .get("at")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default(),
                    event.get("turn_id").and_then(serde_json::Value::as_str),
                )
            })
            .collect();
        let lone = boundaries_that_kept_a_lone_prompt_0_93(&facts);
        for at in lone {
            if let Some(inner) = events.get_mut(at).and_then(|event| event.get_mut("event")) {
                count_a_lone_prompt_as_no_recent_turn_0_93(inner);
            }
        }
    }
}

/// Each session's counters in an archive from before 0.92 name no tool it called, as a row the
/// store held then does after its ledger step. A session that names some already keeps them.
fn record_tools_used_in_archive_0_92(document: &mut serde_json::Value) {
    let Some(sessions) = document
        .get_mut("sessions")
        .and_then(|sessions| sessions.as_array_mut())
    else {
        return;
    };
    for session in sessions {
        if let Some(stats) = session
            .get_mut("stats")
            .and_then(|stats| stats.as_object_mut())
        {
            stats
                .entry("tools_used")
                .or_insert_with(|| serde_json::json!([]));
        }
    }
}

/// Each copy a compaction kept, in an archive from before 0.89, says where it was said: the turn
/// and the time of the event its chain of copies starts from, an earlier position at each link.
/// A copy that says already is left as it is.
fn say_where_kept_copies_were_said_0_89(document: &mut serde_json::Value) {
    let Some(sessions) = document
        .get_mut("sessions")
        .and_then(|sessions| sessions.as_array_mut())
    else {
        return;
    };
    for session in sessions {
        let Some(events) = session
            .get_mut("events")
            .and_then(|events| events.as_array_mut())
        else {
            continue;
        };
        let link = |events: &[serde_json::Value], position: usize| {
            events
                .get(position)
                .and_then(|event| event.get("copy_of"))
                .and_then(serde_json::Value::as_u64)
                .and_then(|original| usize::try_from(original).ok())
                .filter(|original| *original < position)
        };
        let said: Vec<(usize, serde_json::Value, serde_json::Value)> = (0..events.len())
            .filter(|position| {
                events
                    .get(*position)
                    .is_some_and(|event| event.get("said_at").is_none())
            })
            .filter_map(|position| {
                let mut root = link(events, position)?;
                while let Some(earlier) = link(events, root) {
                    root = earlier;
                }
                let root = events.get(root)?;
                Some((
                    position,
                    root.get("turn_id").cloned().unwrap_or_default(),
                    root.get("at").cloned().unwrap_or_default(),
                ))
            })
            .collect();
        for (position, turn, at) in said {
            if let Some(event) = events
                .get_mut(position)
                .and_then(|event| event.as_object_mut())
            {
                if !turn.is_null() {
                    event.insert("said_turn_id".to_string(), turn);
                }
                event.insert("said_at".to_string(), at);
            }
        }
    }
}

/// [`kept_copies_0_87`] over each session of an archive: every event names the position of the one
/// it copies, or none, which an archive from before 0.87 does not, and a session whose events all
/// say already is left alone.
fn link_kept_copies_0_87(document: &mut serde_json::Value) {
    let Some(sessions) = document
        .get_mut("sessions")
        .and_then(|sessions| sessions.as_array_mut())
    else {
        return;
    };
    for session in sessions {
        let Some(events) = session
            .get_mut("events")
            .and_then(|events| events.as_array_mut())
        else {
            continue;
        };
        if events.iter().all(|event| event.get("copy_of").is_some()) {
            continue;
        }
        let links: std::collections::HashMap<usize, usize> = {
            let facts: Vec<RowFacts087<'_, Option<&serde_json::Value>>> = events
                .iter()
                .map(|event| {
                    let inner = event.get("event");
                    (
                        inner
                            .and_then(|inner| inner.get("CompactBoundary"))
                            .is_some(),
                        inner.and_then(|inner| inner.get("Append")).is_some(),
                        event
                            .get("at")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or_default(),
                        event.get("turn_id").and_then(serde_json::Value::as_str),
                        inner,
                    )
                })
                .collect();
            kept_copies_0_87(&facts).into_iter().collect()
        };
        for (position, event) in events.iter_mut().enumerate() {
            if let Some(event) = event.as_object_mut() {
                event.entry("copy_of").or_insert(
                    links
                        .get(&position)
                        .map_or(serde_json::Value::Null, |original| (*original).into()),
                );
            }
        }
    }
}

/// [`record_compaction_0_84`] over every event of every session in an archive.
fn record_compactions_0_84(document: &mut serde_json::Value) {
    let Some(sessions) = document
        .get_mut("sessions")
        .and_then(|sessions| sessions.as_array_mut())
    else {
        return;
    };
    for session in sessions {
        if let Some(events) = session
            .get_mut("events")
            .and_then(|events| events.as_array_mut())
        {
            for event in events {
                if let Some(event) = event.get_mut("event") {
                    record_compaction_0_84(event);
                }
            }
        }
    }
}

/// [`record_checkpoint_0_88`] over every event of every session in an archive.
fn record_checkpoints_0_88(document: &mut serde_json::Value) {
    let Some(sessions) = document
        .get_mut("sessions")
        .and_then(|sessions| sessions.as_array_mut())
    else {
        return;
    };
    for session in sessions {
        if let Some(events) = session
            .get_mut("events")
            .and_then(|events| events.as_array_mut())
        {
            for event in events {
                if let Some(event) = event.get_mut("event") {
                    record_checkpoint_0_88(event);
                }
            }
        }
    }
}

/// [`record_written_summary_0_88`] over every event of every session in an archive.
fn record_written_summaries_0_88(document: &mut serde_json::Value) {
    let Some(sessions) = document
        .get_mut("sessions")
        .and_then(|sessions| sessions.as_array_mut())
    else {
        return;
    };
    for session in sessions {
        if let Some(events) = session
            .get_mut("events")
            .and_then(|events| events.as_array_mut())
        {
            for event in events {
                if let Some(event) = event.get_mut("event") {
                    record_written_summary_0_88(event);
                }
            }
        }
    }
}

/// Every 0.70 rename, old name to new: the three todo tools became the checklist tools.
const RENAMES_0_70: &[(&str, &str)] = &[
    ("todo_edit", "checklist_edit"),
    ("todo_read", "checklist_read"),
    ("todo_write", "checklist_add"),
];

/// The 0.70 name of `name`, when 0.70 renamed it.
fn renamed_0_70(name: &str) -> Option<&'static str> {
    RENAMES_0_70
        .iter()
        .find(|(from, _)| *from == name)
        .map(|(_, to)| *to)
}

/// Apply every 0.70 rename under `value`, at any depth, and report whether anything changed: a
/// `tool_use` block by its name, its `input` left as it was, and every `denied_tools` list.
///
/// The input is left alone on purpose. The checklist is recovered by replaying these calls, and a
/// call whose input is the old shape does not parse under the new one, so it counts for nothing:
/// the list it built never outlived its process, and 0.70 does not invent one.
///
/// One walk serves the ledger step and the archive door, the two places an older shape is
/// converted. Names are matched whole, so an MCP tool that contains one as a substring is left
/// alone.
fn rename_tools_0_70(value: &mut serde_json::Value) -> bool {
    match value {
        serde_json::Value::Object(object) => {
            let is_call = object.get("type").and_then(|kind| kind.as_str()) == Some("tool_use");
            let mut changed = false;
            if is_call
                && let Some(to) = object
                    .get("name")
                    .and_then(|name| name.as_str())
                    .and_then(renamed_0_70)
            {
                object.insert(
                    "name".to_string(),
                    serde_json::Value::String(to.to_string()),
                );
                changed = true;
            }
            if let Some(list) = object
                .get_mut("denied_tools")
                .and_then(|list| list.as_array_mut())
            {
                for entry in list.iter_mut() {
                    if let Some(to) = entry.as_str().and_then(renamed_0_70) {
                        *entry = serde_json::Value::String(to.to_string());
                        changed = true;
                    }
                }
            }
            for (key, child) in object.iter_mut() {
                if is_call && key == "input" {
                    continue;
                }
                changed |= rename_tools_0_70(child);
            }
            changed
        }
        serde_json::Value::Array(items) => {
            let mut changed = false;
            for item in items {
                changed |= rename_tools_0_70(item);
            }
            changed
        }
        _ => false,
    }
}

/// [`rename_tools_0_70`] over a sub-agent spec held as a JSON string, as the session row and the
/// archive both hold it. `None` when nothing changed or the string is not JSON.
fn rename_tools_0_70_in_spec(spec: &str) -> Option<String> {
    let mut value: serde_json::Value = serde_json::from_str(spec).ok()?;
    if !rename_tools_0_70(&mut value) {
        return None;
    }
    serde_json::to_string(&value).ok()
}

/// The checklist a boundary written before 0.70 recorded: none, as the current shape spells it.
fn empty_checklist_snapshot_0_70() -> serde_json::Value {
    serde_json::json!({"next_id": 1, "items": []})
}

/// Give a `CompactBoundary` event the checklist snapshot 0.70 records, where it has none, and
/// report whether it had none. The event is the externally tagged value both the store row and
/// the archive hold.
fn snapshot_checklist_0_70(event: &mut serde_json::Value) -> bool {
    let Some(boundary) = event
        .get_mut("CompactBoundary")
        .and_then(|boundary| boundary.as_object_mut())
    else {
        return false;
    };
    if boundary.contains_key("checklist_snapshot") {
        return false;
    }
    boundary.insert(
        "checklist_snapshot".to_string(),
        empty_checklist_snapshot_0_70(),
    );
    true
}

/// [`snapshot_checklist_0_70`] over every event of every session in an archive.
fn snapshot_checklists_0_70(document: &mut serde_json::Value) {
    let Some(sessions) = document
        .get_mut("sessions")
        .and_then(|sessions| sessions.as_array_mut())
    else {
        return;
    };
    for session in sessions {
        if let Some(events) = session
            .get_mut("events")
            .and_then(|events| events.as_array_mut())
        {
            for event in events {
                if let Some(event) = event.get_mut("event") {
                    snapshot_checklist_0_70(event);
                }
            }
        }
    }
}

/// The text the loop wrote before 0.70 to coax a visible reply, frozen here: the step that reads
/// it back must not follow the loop's wording.
const THINKING_ONLY_NUDGE_0_70: &str = "[Your previous response contained no visible output. \
                                        Please continue and produce a user-visible response.]";
/// What the checklist nudge 0.70's development builds wrote opened with, frozen likewise.
const CHECKLIST_NUDGE_PREFIX_0_70: &str = "[Checklist:";

/// The block 0.70 writes for a nudge whose text is `text`, or `None` for text that is not one.
fn nudge_block_0_70(text: &str) -> Option<serde_json::Value> {
    let kind = if text == THINKING_ONLY_NUDGE_0_70 {
        "visible_reply"
    } else if text.starts_with(CHECKLIST_NUDGE_PREFIX_0_70) {
        "checklist"
    } else {
        return None;
    };
    Some(serde_json::json!({"type": "nudge", "kind": kind, "text": text}))
}

/// Give an `Append` event whose user message is a nudge written as one text block the nudge's own
/// block, and report whether it was one. The event is the externally tagged value the archive
/// holds.
fn block_nudge_0_70(event: &mut serde_json::Value) -> bool {
    let Some(message) = event
        .get_mut("Append")
        .and_then(|message| message.as_object_mut())
    else {
        return false;
    };
    if message.get("role").and_then(|role| role.as_str()) != Some("user") {
        return false;
    }
    let block = match message
        .get("content")
        .and_then(|content| content.as_array())
        .map(Vec::as_slice)
    {
        Some([only]) if only.get("type").and_then(|kind| kind.as_str()) == Some("text") => only
            .get("text")
            .and_then(|text| text.as_str())
            .and_then(nudge_block_0_70),
        _ => None,
    };
    let Some(block) = block else {
        return false;
    };
    message.insert("content".to_string(), serde_json::Value::Array(vec![block]));
    true
}

/// [`block_nudge_0_70`] over every event of an archive.
fn block_nudges_0_70(document: &mut serde_json::Value) {
    let Some(sessions) = document
        .get_mut("sessions")
        .and_then(|sessions| sessions.as_array_mut())
    else {
        return;
    };
    for session in sessions {
        if let Some(events) = session
            .get_mut("events")
            .and_then(|events| events.as_array_mut())
        {
            for event in events {
                if let Some(event) = event.get_mut("event") {
                    block_nudge_0_70(event);
                }
            }
        }
    }
}

/// Every `user` row holding a nudge as plain text becomes a `user_blocks` row holding the
/// nudge's block. A `user` row is text and nothing else, so a row already converted is not
/// matched again.
fn nudges_are_blocks(transaction: &rusqlite::Transaction<'_>) -> rusqlite::Result<()> {
    let rows: Vec<(i64, String)> = {
        let mut statement = transaction.prepare(
            "SELECT id, content FROM messages WHERE kind = 'user' AND (content = ?1 OR content \
             LIKE ?2)",
        )?;
        let rows = statement.query_map(
            rusqlite::params![
                THINKING_ONLY_NUDGE_0_70,
                format!("{CHECKLIST_NUDGE_PREFIX_0_70}%")
            ],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    for (id, content) in rows {
        let Some(block) = nudge_block_0_70(&content) else {
            continue;
        };
        let encoded = match serde_json::to_string(&serde_json::Value::Array(vec![block])) {
            Ok(encoded) => encoded,
            Err(error) => {
                return Err(rusqlite::Error::ToSqlConversionFailure(Box::new(error)));
            }
        };
        transaction.execute(
            "UPDATE messages SET kind = 'user_blocks', content = ?1 WHERE id = ?2",
            rusqlite::params![encoded, id],
        )?;
    }
    Ok(())
}

/// Every `compact_boundary` row takes the checklist snapshot 0.70 records, an empty list, where
/// it has none. Rows that carry one are left alone, so a replay changes nothing.
fn boundaries_carry_a_checklist_snapshot(
    transaction: &rusqlite::Transaction<'_>,
) -> rusqlite::Result<()> {
    let rows: Vec<(i64, String)> = {
        let mut statement = transaction
            .prepare("SELECT id, content FROM messages WHERE kind = 'compact_boundary'")?;
        let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    for (id, content) in rows {
        let Ok(mut value) = serde_json::from_str::<serde_json::Value>(&content) else {
            continue;
        };
        if !snapshot_checklist_0_70(&mut value) {
            continue;
        }
        let encoded = match serde_json::to_string(&value) {
            Ok(encoded) => encoded,
            Err(error) => {
                return Err(rusqlite::Error::ToSqlConversionFailure(Box::new(error)));
            }
        };
        transaction.execute(
            "UPDATE messages SET content = ?1 WHERE id = ?2",
            rusqlite::params![encoded, id],
        )?;
    }
    Ok(())
}

/// Every stored call of a todo tool, and every sub-agent spec that denies one, takes the
/// checklist tool's name; a finished background task that ran one is renamed the same way.
fn tool_calls_take_their_checklist_names(
    transaction: &rusqlite::Transaction<'_>,
) -> rusqlite::Result<()> {
    let rows: Vec<(i64, String)> = {
        let mut statement =
            transaction.prepare("SELECT id, content FROM messages WHERE content LIKE '%todo_%'")?;
        let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    for (id, content) in rows {
        let Ok(mut value) = serde_json::from_str::<serde_json::Value>(&content) else {
            continue;
        };
        if !rename_tools_0_70(&mut value) {
            continue;
        }
        let encoded = match serde_json::to_string(&value) {
            Ok(encoded) => encoded,
            Err(error) => {
                return Err(rusqlite::Error::ToSqlConversionFailure(Box::new(error)));
            }
        };
        transaction.execute(
            "UPDATE messages SET content = ?1 WHERE id = ?2",
            rusqlite::params![encoded, id],
        )?;
    }
    let specs: Vec<(String, String)> = {
        let mut statement = transaction.prepare(
            "SELECT id, subagent_spec_json FROM sessions WHERE subagent_spec_json IS NOT NULL",
        )?;
        let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    for (id, spec) in specs {
        if let Some(renamed) = rename_tools_0_70_in_spec(&spec) {
            transaction.execute(
                "UPDATE sessions SET subagent_spec_json = ?1 WHERE id = ?2",
                rusqlite::params![renamed, id],
            )?;
        }
    }
    for (from, to) in RENAMES_0_70 {
        transaction.execute(
            "UPDATE background_tasks SET tool = ?2 WHERE tool = ?1",
            rusqlite::params![from, to],
        )?;
    }
    Ok(())
}

/// Give each session the turns 0.70 records, none, and each event the turn it names, none: an
/// older archive carries no turn rows, so its messages name no turn, as rows written before the
/// table existed do in a migrated store.
fn record_turns_0_70(document: &mut serde_json::Value) {
    let Some(sessions) = document
        .get_mut("sessions")
        .and_then(|sessions| sessions.as_array_mut())
    else {
        return;
    };
    for session in sessions {
        let Some(fields) = session.as_object_mut() else {
            continue;
        };
        fields
            .entry("turns")
            .or_insert_with(|| serde_json::Value::Array(Vec::new()));
        if let Some(events) = fields
            .get_mut("events")
            .and_then(|events| events.as_array_mut())
        {
            for event in events {
                if let Some(event) = event.as_object_mut() {
                    event.entry("turn_id").or_insert(serde_json::Value::Null);
                }
            }
        }
    }
}

/// The turn position 0.67 records on each session's stats, by the rule the store's own step
/// applies: a session with turns behind it numbers nothing, `null`, and one without numbers from
/// its next turn, zero in both. Only where absent, so an archive that carries one is kept and a
/// second pass changes nothing.
fn number_turns_0_67(document: &mut serde_json::Value) {
    let Some(sessions) = document
        .get_mut("sessions")
        .and_then(|sessions| sessions.as_array_mut())
    else {
        return;
    };
    for session in sessions {
        let Some(stats) = session
            .get_mut("stats")
            .and_then(|stats| stats.as_object_mut())
        else {
            continue;
        };
        let turns = stats
            .get("turns")
            .and_then(|turns| turns.as_u64())
            .unwrap_or(0);
        stats.entry("turn_position").or_insert_with(|| {
            if turns > 0 {
                serde_json::Value::Null
            } else {
                serde_json::json!({"prompt_index": 0, "turn_index": 0})
            }
        });
    }
}

/// Every field 0.65 requires that 0.60 through 0.64 added without a bump, filled where absent with
/// the value its absence meant: no image bytes, no approvals, no roots beyond `cwd`, no spawn
/// terms, no profile named. Only where absent, so a field the archive did write is kept and a
/// second pass changes nothing.
fn require_fields_0_65(document: &mut serde_json::Value) {
    if let Some(envelope) = document.as_object_mut() {
        envelope
            .entry("blobs")
            .or_insert_with(|| serde_json::Value::Array(Vec::new()));
    }
    if let Some(sessions) = document
        .get_mut("sessions")
        .and_then(|sessions| sessions.as_array_mut())
    {
        for session in sessions {
            let Some(fields) = session.as_object_mut() else {
                continue;
            };
            fields
                .entry("approvals")
                .or_insert(serde_json::Value::Bool(false));
            fields
                .entry("additional_roots")
                .or_insert_with(|| serde_json::Value::Array(Vec::new()));
            fields
                .entry("subagent_spec_json")
                .or_insert(serde_json::Value::Null);
            fields
                .entry("profile")
                .or_insert_with(|| serde_json::Value::String(String::new()));
        }
    }
}

/// Every stored call, sub-agent spec and finished task takes its 0.60 name.
///
/// A stale name in a stored call is display; in a `denied_tools` list it is a denial that has
/// silently stopped applying, which is why specs are converted rather than tolerated. Rows are
/// selected broadly and written only when the walk changed something, so a replay writes nothing.
fn tool_calls_take_their_class_first_names(
    transaction: &rusqlite::Transaction<'_>,
) -> rusqlite::Result<()> {
    let rows: Vec<(i64, String)> = {
        let mut statement = transaction.prepare(
            "SELECT id, content FROM messages WHERE content LIKE '%\"type\":\"tool_use\"%'",
        )?;
        let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    for (id, content) in rows {
        let Ok(mut value) = serde_json::from_str::<serde_json::Value>(&content) else {
            continue;
        };
        if !rename_tools_0_60(&mut value) {
            continue;
        }
        let encoded = match serde_json::to_string(&value) {
            Ok(encoded) => encoded,
            Err(error) => {
                return Err(rusqlite::Error::ToSqlConversionFailure(Box::new(error)));
            }
        };
        transaction.execute(
            "UPDATE messages SET content = ?1 WHERE id = ?2",
            rusqlite::params![encoded, id],
        )?;
    }
    let specs: Vec<(String, String)> = {
        let mut statement = transaction.prepare(
            "SELECT id, subagent_spec_json FROM sessions WHERE subagent_spec_json IS NOT NULL",
        )?;
        let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    for (id, spec) in specs {
        if let Some(renamed) = rename_tools_0_60_in_spec(&spec) {
            transaction.execute(
                "UPDATE sessions SET subagent_spec_json = ?1 WHERE id = ?2",
                rusqlite::params![renamed, id],
            )?;
        }
    }
    for (from, to) in RENAMES_0_60 {
        transaction.execute(
            "UPDATE background_tasks SET tool = ?2 WHERE tool = ?1",
            rusqlite::params![from, to],
        )?;
    }
    Ok(())
}

/// Every scheduled job whose gate calls a tool by name takes the tool's 0.60 name.
///
/// A gate names a read-only tool a watcher wants, `file_read` or `web_fetch` among the built-ins,
/// and the scheduler withholds a job whose gate names no tool; left alone, every such job would
/// stop firing on the first launch after the rename. The spec is one JSON value with the probe
/// under `tool`, as `GateProbe` serializes it; only the name is touched.
#[allow(
    clippy::indexing_slicing,
    reason = "a shipped step's text is frozen by the ledger digest; its indexes are bounded in place"
)]
fn gate_tools_take_their_class_first_names(
    transaction: &rusqlite::Transaction<'_>,
) -> rusqlite::Result<()> {
    // A store an earlier build left without the gate columns has no gates to convert.
    if !table_has_column(transaction, "scheduled_jobs", "gate_kind")?
        || !table_has_column(transaction, "scheduled_jobs", "gate_spec_json")?
    {
        return Ok(());
    }
    let rows: Vec<(String, String)> = {
        let mut statement = transaction.prepare(
            "SELECT id, gate_spec_json FROM scheduled_jobs \
             WHERE gate_kind = 'tool' AND gate_spec_json IS NOT NULL",
        )?;
        let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    for (id, spec) in rows {
        let Ok(mut value) = serde_json::from_str::<serde_json::Value>(&spec) else {
            continue;
        };
        let Some(to) = value
            .get("tool")
            .and_then(|tool| tool.get("name"))
            .and_then(|name| name.as_str())
            .and_then(renamed_0_60)
        else {
            continue;
        };
        value["tool"]["name"] = serde_json::Value::String(to.to_string());
        let encoded = match serde_json::to_string(&value) {
            Ok(encoded) => encoded,
            Err(error) => {
                return Err(rusqlite::Error::ToSqlConversionFailure(Box::new(error)));
            }
        };
        transaction.execute(
            "UPDATE scheduled_jobs SET gate_spec_json = ?1 WHERE id = ?2",
            rusqlite::params![encoded, id],
        )?;
    }
    Ok(())
}

/// 0.64: `title` and `pinned_at` on `sessions`, and the contentless full-text index over the
/// conversation's words that `meka session search` reads.
///
/// The index is created empty and never filled here. What a message's words are is Meka's own
/// reading of the row, which a migration may not call, so `crate::search::reconcile_index`
/// indexes every row it finds missing on the open that follows this step. A later step that
/// rewrites `messages.content` must `DELETE FROM messages_fts`, and that same pass re-indexes
/// what it emptied.
fn sessions_take_a_title_a_pin_and_a_search_index(
    transaction: &rusqlite::Transaction<'_>,
) -> rusqlite::Result<()> {
    for (column, statement) in [
        ("title", "ALTER TABLE sessions ADD COLUMN title TEXT"),
        (
            "pinned_at",
            "ALTER TABLE sessions ADD COLUMN pinned_at TEXT",
        ),
    ] {
        if !table_has_column(transaction, "sessions", column)? {
            transaction.execute_batch(statement)?;
        }
    }
    transaction.execute_batch(
        "CREATE VIRTUAL TABLE IF NOT EXISTS messages_fts USING fts5(
             text,
             content = '',
             contentless_delete = 1,
             tokenize = 'porter unicode61'
         );",
    )
}

/// A root row that recorded no level takes `[permissions].default` once `config.toml` reads.
///
/// [`sessions_carry_approvals`] stamps such a row only when the caller could read the file, and
/// the ledger moved past it either way, so a launch against an unreadable config left the row
/// without a level and nothing came back for it. This step keeps the frozen step's statement and
/// takes the refusal [`sessions_name_their_provider`] makes for a profile: with a row to stamp and
/// no file to take the level from, it errors, which aborts the transaction and leaves the store as
/// it was for a later run that can read the file. A sub-agent's row is left alone, since its level
/// travels in `subagent_spec_json`, and a caller that read the file and names no level leaves the
/// rows as the frozen step did. Only a row with nothing is written, so a replay finds nothing to
/// do.
fn root_rows_take_the_default_level_once_the_config_reads(
    transaction: &rusqlite::Transaction<'_>,
    context: &Context,
) -> rusqlite::Result<()> {
    let bare: i64 = transaction.query_row(
        "SELECT COUNT(*) FROM sessions
         WHERE permission IS NULL
           AND parent_session_id IS NULL
           AND subagent_spec_json IS NULL",
        [],
        |row| row.get(0),
    )?;
    if bare == 0 {
        return Ok(());
    }
    if context.config_unreadable {
        // `InvalidParameterName` for the reason the 0.44 step gives: the one variant that carries
        // an arbitrary message without enabling a rusqlite feature for a single error path.
        return Err(rusqlite::Error::InvalidParameterName(format!(
            "cannot record a level for {bare} root session(s) while config.toml cannot be read; \
             fix the file and start Meka again"
        )));
    }
    if !context.default_permission.is_empty() {
        transaction.execute(
            "UPDATE sessions SET permission = ?1
             WHERE permission IS NULL
               AND parent_session_id IS NULL
               AND subagent_spec_json IS NULL",
            [&context.default_permission],
        )?;
    }
    Ok(())
}

/// Bind each MCP credential to the endpoint it is presented to: the column, then every row, to
/// the URL `context` says its server is configured with. A row no configured server claims stays
/// bound to none and is never presented. Refused, aborting the transaction, while a row is to be
/// bound and the caller could not read `config.toml`, or could not resolve its server's `url`, so
/// the binding is made on a later run that can rather than to nothing or to the literal. Safe to
/// replay: a store that has the column has been through this step, and is left alone.
fn mcp_credentials_name_their_endpoint(
    transaction: &rusqlite::Transaction<'_>,
    context: &Context,
) -> rusqlite::Result<()> {
    let columns = {
        let mut statement = transaction.prepare("SELECT name FROM pragma_table_info(?1)")?;
        let rows = statement.query_map(["mcp_credentials"], |row| row.get::<_, String>(0))?;
        rows.collect::<rusqlite::Result<Vec<String>>>()?
    };
    // Bound in the run that adds the column and in no other: a replay finds every row through this
    // step already, and an empty endpoint then is a credential deliberately bound to no server,
    // which a server of the same name added since must not adopt.
    if columns.iter().any(|column| column == "endpoint") {
        return Ok(());
    }
    transaction.execute_batch(
        "ALTER TABLE mcp_credentials ADD COLUMN endpoint TEXT NOT NULL DEFAULT ''",
    )?;
    let unbound: i64 =
        transaction.query_row("SELECT COUNT(*) FROM mcp_credentials", [], |row| row.get(0))?;
    if unbound == 0 {
        return Ok(());
    }
    if context.config_unreadable {
        // `InvalidParameterName` for the reason the 0.44 step gives.
        return Err(rusqlite::Error::InvalidParameterName(format!(
            "cannot bind {unbound} MCP credential(s) to their servers while config.toml cannot be \
             read; fix the file and start Meka again"
        )));
    }
    for (server, endpoint) in &context.mcp_endpoints {
        match endpoint {
            Ok(endpoint) => {
                transaction.execute(
                    "UPDATE mcp_credentials SET endpoint = ?2 WHERE server = ?1",
                    rusqlite::params![server, endpoint],
                )?;
            }
            Err(why) => {
                let held: i64 = transaction.query_row(
                    "SELECT COUNT(*) FROM mcp_credentials WHERE server = ?1",
                    [server],
                    |row| row.get(0),
                )?;
                // Refused rather than bound to the literal, which would hold the credential for a
                // URL no connect reaches, for good.
                if held > 0 {
                    return Err(rusqlite::Error::InvalidParameterName(format!(
                        "cannot bind {held} MCP credential(s) to '{server}' while its `url` does \
                         not resolve: {why}; start Meka again where it does"
                    )));
                }
            }
        }
    }
    Ok(())
}

/// The profile named by the only stored credential, when there is exactly one.
///
/// Ambiguity is not resolved by picking: with two credentials there is no evidence here about which
/// of them ran any given session, and a confident wrong answer is worse than an admitted absence.
fn sole_credential(transaction: &rusqlite::Transaction<'_>) -> rusqlite::Result<Option<String>> {
    let mut statement = transaction.prepare("SELECT profile FROM provider_credentials LIMIT 2")?;
    let profiles = statement
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<String>>>()?;
    match profiles.as_slice() {
        [only] => Ok(Some(only.clone())),
        _ => Ok(None),
    }
}

fn predicate_for(fire: &str) -> Option<&'static str> {
    match fire {
        "on-change" => Some("changed"),
        "on-success" => Some("succeeded"),
        _ => None,
    }
}

/// Build a store at head, for a test that needs the schema without a whole
/// [`crate::Store`].
///
/// Deliberately [`plan`] then [`apply`], the same pair production calls, rather than a private loop
/// over `MIGRATIONS`. A second way to build the schema is a second thing that can be right while
/// the real one is wrong, and the tests that would notice are exactly the ones using this.
#[cfg(test)]
pub(crate) fn create_for_test(connection: &mut rusqlite::Connection) -> Result<()> {
    let plan = plan(connection)?;
    Ok(apply(connection, plan, &Context::default())?)
}

/// The baseline DDL, for a test that needs to plant a store shaped the way an older Meka left one.
#[cfg(test)]
pub(crate) fn baseline_for_test() -> &'static str {
    BASELINE_0_42
}

#[cfg(test)]
mod tests;
