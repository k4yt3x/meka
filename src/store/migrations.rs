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

use crate::error::{MekaError, Result};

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
/// This is the one loosening of rule 2, and the line it draws is between *receiving* data and
/// *calling* code to get it. `Gate::spec` can start meaning something else the day the gate types
/// are refactored, years after the stores it ran against stopped being able to notice; a `String`
/// cannot. So a migration may take one of these and may not reach for a function.
///
/// **Append only, like the ledger itself.** A shipped step's inputs are part of what is frozen
/// about it: adding a field for a later step is additive and safe, but renaming or removing one
/// silently rewrites what an already-run step would do.
#[derive(Debug, Clone, Default)]
pub(crate) struct Context {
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
    pub(crate) fn adopting(profile: Option<&str>) -> Self {
        Self {
            default_provider: profile.unwrap_or_default().to_string(),
            config_unreadable: false,
            default_permission: String::new(),
            mcp_endpoints: Vec::new(),
            chatgpt_origins: Vec::new(),
        }
    }

    /// The same, with the level a session that never recorded one adopts.
    pub(crate) fn starting_at(mut self, permission: &str) -> Self {
        self.default_permission = permission.to_string();
        self
    }

    /// The same, with the endpoint each configured MCP server's credentials are bound to.
    pub(crate) fn binding_mcp_credentials_to(
        mut self,
        endpoints: Vec<(String, std::result::Result<String, String>)>,
    ) -> Self {
        self.mcp_endpoints = endpoints;
        self
    }

    /// The same, with the endpoint each `chatgpt-subscription` profile's reasoning was sealed at.
    pub(crate) fn sealing_chatgpt_reasoning_at(mut self, origins: Vec<(String, String)>) -> Self {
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
    pub(crate) fn on_unreadable_config() -> Self {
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
];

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
/// a migration may not call for, so it is left empty for `crate::store::search::reconcile_index`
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
/// without consulting the busy handler at all, which is the same reason [`crate::store::memory`]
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
/// The FTS *triggers* are deliberately absent. `crate::store::memory`'s `sync_triggers` owns their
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
/// `crate::store::memory::reconcile_index`, which owns them and nothing else creates. The column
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
pub(crate) fn bring_memory_file_forward(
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
/// can only be a person's.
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
        | Some(ARCHIVE_FORMAT_0_95_DEVELOPMENT) => {}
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
    document["format_version"] = current.into();
    true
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
/// reading of the row, which a migration may not call, so `crate::store::search::reconcile_index`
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
/// [`crate::store::Store`].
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
mod tests {
    use super::*;

    fn connection_for_test() -> rusqlite::Connection {
        rusqlite::Connection::open_in_memory().expect("an in-memory database")
    }

    /// The schema as SQLite understands it, rather than as it was typed.
    ///
    /// Compared structurally because the two paths this file cares about cannot produce identical
    /// text even when they are identical schemas: one runs `CREATE TABLE`, the other runs that plus
    /// `ALTER TABLE ADD`/`DROP COLUMN`, and SQLite rewrites `sqlite_master.sql` differently for
    /// each. `pragma_table_info` answers what the columns actually are, which is the thing that has
    /// to match.
    fn fingerprint(connection: &rusqlite::Connection) -> String {
        let objects: Vec<(String, String)> = {
            let mut statement = connection
                .prepare(
                    "SELECT type, name FROM sqlite_master WHERE name NOT LIKE 'sqlite_%' \
                     ORDER BY type, name",
                )
                .expect("sqlite_master is readable");
            let rows = statement
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
                .expect("sqlite_master rows");
            rows.collect::<rusqlite::Result<_>>()
                .expect("sqlite_master rows")
        };
        let mut lines = Vec::new();
        for (kind, name) in objects {
            lines.push(format!("{kind} {name}"));
            if kind != "table" {
                continue;
            }
            let mut statement = connection
                .prepare(
                    "SELECT cid, name, type, \"notnull\", ifnull(dflt_value, ''), pk \
                     FROM pragma_table_info(?1) ORDER BY cid",
                )
                .expect("pragma_table_info is queryable");
            let columns = statement
                .query_map([&name], |row| {
                    Ok(format!(
                        "  {} {} {} notnull={} default={} pk={}",
                        row.get::<_, i64>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, i64>(3)?,
                        row.get::<_, String>(4)?,
                        row.get::<_, i64>(5)?,
                    ))
                })
                .expect("column rows")
                .collect::<rusqlite::Result<Vec<_>>>()
                .expect("column rows");
            lines.extend(columns);
        }
        lines.join("\n")
    }

    /// Bring a baseline store to where the binary before the named entry left it: every earlier
    /// step run, and stamped as such. Returns that version, which is what `plan` reports as `from`.
    ///
    /// By name rather than by `head - 1`, so a test about one entry keeps testing that entry after
    /// the next one is appended.
    fn stopped_before(connection: &mut rusqlite::Connection, name: &str) -> u32 {
        let position = MIGRATIONS
            .iter()
            .position(|migration| migration.name == name)
            .unwrap_or_else(|| panic!("no ledger entry named {name}"));
        {
            let transaction = connection.transaction().expect("transaction");
            for migration in MIGRATIONS.iter().take(position) {
                match &migration.step {
                    Step::Sql(sql) => transaction.execute_batch(sql),
                    Step::Rust(run) => run(&transaction),
                    Step::Contextual(run) => run(&transaction, &Context::adopting(Some("p"))),
                }
                .unwrap_or_else(|error| panic!("{} failed: {error}", migration.name));
            }
            transaction.commit().expect("commit");
        }
        connection
            .execute_batch(&format!("PRAGMA user_version = {position};"))
            .expect("stamp the version that binary would have written");
        position as u32
    }

    /// A store as the 0.42 binary left one: the baseline shape, and nothing in `user_version`.
    fn store_as_0_42_left_it() -> rusqlite::Connection {
        let connection = connection_for_test();
        connection
            .execute_batch(BASELINE_0_42)
            .expect("the baseline builds");
        connection
    }

    fn plant_job(
        connection: &rusqlite::Connection,
        id: &str,
        command: Option<&str>,
        fire: Option<&str>,
    ) {
        connection
            .execute(
                "INSERT INTO sessions (id, created_at, updated_at) VALUES ('s', 'now', 'now') \
                 ON CONFLICT(id) DO NOTHING",
                [],
            )
            .expect("a session to hang the job from");
        connection
            .execute(
                "INSERT INTO scheduled_jobs \
                 (id, session_id, kind, spec, prompt, gate_command, gate_fire, gate_permission, \
                  created_at, next_fire_at) \
                 VALUES (?1, 's', 'every', '30s', 'p', ?2, ?3, 'unrestricted', 'now', 'later')",
                rusqlite::params![id, command, fire],
            )
            .expect("a planted job");
    }

    fn gate_of(connection: &rusqlite::Connection, id: &str) -> (Option<String>, Option<String>) {
        connection
            .query_row(
                "SELECT gate_kind, gate_spec_json FROM schedules WHERE id = ?1",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("the row survives")
    }

    /// A fresh install runs the whole chain; an existing store starts partway along it. Those are
    /// two different paths through the same ledger and they must land in the same place. What this
    /// catches is a migration that behaves differently depending on whether the objects it touches
    /// were created a moment ago or were already there: `gates_become_kind_and_spec` has exactly
    /// such a branch in its `has("gate_command")` early return, and a future step guarded the same
    /// way is the likely place for it to happen again.
    ///
    /// It does **not** catch a column added to `BASELINE_0_42` instead of appended as a new
    /// migration, because the 0.42 fixture below is built from that same constant, so an edit lands
    /// in both paths and they agree. Verified by making that exact edit: this test passed and
    /// `the_ledger_is_append_only` failed. That one is the guard for edits; this one is the guard
    /// for divergence.
    #[test]
    fn a_fresh_store_and_an_upgraded_one_have_the_same_schema() {
        let mut built_from_scratch = connection_for_test();
        create_for_test(&mut built_from_scratch).expect("a fresh store reaches head");

        let mut carried_forward = store_as_0_42_left_it();
        let plan = plan(&carried_forward).expect("a 0.42 store is classified");
        assert_eq!(plan.from, 1, "the baseline is version 1, not a fresh store");
        apply(&mut carried_forward, plan, &Context::default()).expect("the remaining steps apply");

        assert_eq!(
            fingerprint(&built_from_scratch),
            fingerprint(&carried_forward),
            "a store built by the whole chain and one carried forward through part of it must end \
             up with the same schema"
        );
    }

    /// Every stopping point in the ledger resumes to the shape a fresh store gets.
    ///
    /// What it does catch: a step that fails or converts differently depending on whether the
    /// objects it touches were made a moment ago by an earlier step or were already there. Every
    /// guarded step is a candidate, and the guards are why this file has so many of them.
    ///
    /// **What it cannot catch is renumbering.** The intermediate store is built by running
    /// `MIGRATIONS[..stopped_at]`, the *current* list, so "a store at version N" means whatever
    /// this build says N is. Delete an entry and the yardstick moves with the ledger: prefix and
    /// suffix still compose to the whole list, the fingerprints still match, and this test passes.
    /// Verified by re-introducing the exact deletion that caused the outage; this test was green
    /// and only [`the_ledger_is_append_only`] failed.
    ///
    /// That is the general shape of every test in this file bar one: the "before" state is built
    /// from the code under test, so no test here can see a defect that depends on what a *previous*
    /// binary left behind. The single guard against renumbering is the hand-written name list in
    /// [`the_ledger_is_append_only`], and it is hand-written for exactly that reason.
    #[test]
    fn every_reachable_version_converges_on_the_fresh_shape() {
        let head = MIGRATIONS.len() as u32;

        let mut reference = store_as_0_42_left_it();
        let reference_plan = plan(&reference).expect("classified");
        apply(
            &mut reference,
            reference_plan,
            &Context::adopting(Some("p")),
        )
        .expect("migrated");
        let expected = fingerprint(&reference);

        for stopped_at in 0..=head {
            // A store as a binary carrying only the first `stopped_at` steps would have left it.
            let mut store = store_as_0_42_left_it();
            {
                let transaction = store.transaction().expect("transaction");
                for migration in MIGRATIONS.iter().take(stopped_at as usize) {
                    match &migration.step {
                        Step::Sql(sql) => transaction.execute_batch(sql),
                        Step::Rust(run) => run(&transaction),
                        Step::Contextual(run) => run(&transaction, &Context::adopting(Some("p"))),
                    }
                    .unwrap_or_else(|error| {
                        panic!(
                            "building a store at {stopped_at} failed on {}: {error}",
                            migration.name
                        )
                    });
                }
                transaction.commit().expect("commit");
            }
            store
                .execute_batch(&format!("PRAGMA user_version = {stopped_at};"))
                .expect("stamp the version that binary would have written");

            // A store at 0 or 1 is classified by shape rather than believed; both are covered by
            // their own tests. What matters here is that the migration completes and converges.
            let step_plan = plan(&store).expect("a store at any reachable version is planned");
            apply(&mut store, step_plan, &Context::adopting(Some("p")))
                .unwrap_or_else(|error| panic!("a store at {stopped_at} must migrate: {error}"));

            assert_eq!(
                fingerprint(&store),
                expected,
                "a store stamped {stopped_at} did not converge on the fresh shape"
            );
            assert_eq!(
                user_version(&store).expect("read the version back"),
                head,
                "a store stamped {stopped_at} did not end up at head"
            );
        }
    }

    /// A store stamped above head is refused, not migrated.
    ///
    /// This fires for a store a *newer* Meka wrote, and that is the only thing it is for. 0.44
    /// briefly relied on it for something else: `sessions_record_their_model_overrides` was deleted
    /// rather than reversed, on the reasoning that an unreleased entry belongs to nobody, and this
    /// refusal was supposed to catch the development stores that shortening the list left stranded
    /// above head. It caught nothing, because the stores that mattered were stamped *below* the new
    /// head, not above it: they skipped the step the hole renumbered past and reported success. The
    /// entry was restored and reversed by an appended step, so the list only ever grows and this
    /// test is back to guarding one thing.
    ///
    /// The refusal has to name the version and change nothing, because the remedy is the user's to
    /// choose: recreate the store, restore the pre-upgrade backup, or converge it by hand.
    #[test]
    fn a_store_stamped_above_head_is_refused_rather_than_migrated() {
        let connection = store_as_0_42_left_it();
        let head = MIGRATIONS.len() as u32;
        connection
            .execute_batch(&format!("PRAGMA user_version = {};", head + 1))
            .expect("stamp it as a newer Meka would");

        let error = plan(&connection).expect_err("a store from the future must not be migrated");
        let message = error.to_string();
        assert!(
            message.contains(&(head + 1).to_string()) && message.contains(&head.to_string()),
            "the refusal names both versions so the user can tell which way to go: {message}"
        );
        assert!(
            message.contains("Nothing has been changed"),
            "and says it did not touch the store: {message}"
        );

        let still_there = user_version(&connection).expect("read the version back");
        assert_eq!(
            still_there,
            head + 1,
            "a refused plan leaves the version exactly as it found it"
        );
    }

    /// Editing a migration that has already shipped changes what new stores get and nothing else,
    /// because the users who ran it will never run it again. Reordering or renaming one does the
    /// same. None of that is visible downstream, so it is checked here rather than hoped for.
    ///
    /// A `Rust` step's body is not covered, and cannot be: it is a function pointer, so only its
    /// name and position are pinned. That matters more than it sounds, because
    /// `gates_become_kind_and_spec` carries five `ADD COLUMN` and two `DROP COLUMN` statements
    /// -- more DDL than anything here covers apart from the baseline. Editing one of those
    /// (a default, say) passes this test *and* the convergence test, since both paths run the
    /// edited step and therefore agree. The conversion tests below pin the gate JSON, not the
    /// DDL. Treat a `Rust` step's body as guarded by review alone.
    /// The pin, so a schema change is a deliberate edit here as well as in the ledger. Prints the
    /// value it found, which is what the failure message needs.
    #[test]
    fn the_head_schema_fingerprint_is_pinned() {
        let mut connection = rusqlite::Connection::open_in_memory().expect("open");
        let plan = plan(&connection).expect("plan");
        apply(&mut connection, plan, &Context::default()).expect("apply");
        let fingerprint = schema_fingerprint(&connection).expect("fingerprint");
        assert_eq!(
            fingerprint, HEAD_SCHEMA_FINGERPRINT,
            "the head schema changed; set HEAD_SCHEMA_FINGERPRINT to {fingerprint} in the same \
             change that appended the migration"
        );
    }

    /// A store that reached head through the ledger passes the guard. Its added columns sit at the
    /// end of each table, where `ALTER TABLE` put them, while a fresh baseline has them inline; a
    /// digest that included the position refused every store that had ever been migrated, which is
    /// every real one.
    #[test]
    fn a_store_migrated_from_the_baseline_passes_the_fingerprint() {
        let mut connection = store_as_0_42_left_it();
        let plan_before = plan(&connection).expect("plan");
        assert!(
            plan_before.has_work(),
            "the baseline store has steps to run"
        );
        apply(&mut connection, plan_before, &Context::default()).expect("apply");
        let plan_after = plan(&connection).expect("a migrated store is a current store");
        assert!(!plan_after.has_work());
        assert_eq!(
            schema_fingerprint(&connection).expect("fingerprint"),
            HEAD_SCHEMA_FINGERPRINT,
            "the migrated shape must digest like the fresh one"
        );
    }

    /// A table Meka did not create is not Meka's shape. Digesting every table in `sqlite_master`
    /// refused a store beside which a replication tool kept its own bookkeeping, and told the user
    /// to copy a `-wal` that would have changed nothing.
    #[test]
    fn a_foreign_table_beside_the_ledger_s_own_is_not_a_shape_change() {
        let mut connection = rusqlite::Connection::open_in_memory().expect("open");
        let plan_before = plan(&connection).expect("plan");
        apply(&mut connection, plan_before, &Context::default()).expect("apply");
        connection
            .execute_batch("CREATE TABLE _litestream_seq (id INTEGER PRIMARY KEY, seq INTEGER)")
            .expect("another tool's table");
        let plan_after = plan(&connection).expect("a foreign table is not the ledger's concern");
        assert!(!plan_after.has_work());
    }

    /// A store stamped at head with some other shape is refused, and the message says what to copy.
    #[test]
    fn a_head_stamped_store_with_another_shape_is_refused() {
        let mut connection = rusqlite::Connection::open_in_memory().expect("open");
        let plan_before = plan(&connection).expect("plan");
        apply(&mut connection, plan_before, &Context::default()).expect("apply");
        assert!(plan(&connection).is_ok(), "a store at head plans cleanly");
        connection
            .execute_batch("ALTER TABLE sessions ADD COLUMN stray TEXT")
            .expect("tamper");
        let error = plan(&connection).expect_err("a tampered head store is refused");
        assert!(
            error.to_string().contains("-wal"),
            "the refusal names the companion files: {error}"
        );
    }

    #[test]
    fn the_ledger_is_append_only() {
        // FNV-1a, written out rather than taken from `DefaultHasher`, whose output Rust explicitly
        // does not promise to keep stable across releases. A test that changes its own expectation
        // when the toolchain moves is not a guard.
        fn digest(input: &str) -> u64 {
            let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
            for byte in input.as_bytes() {
                hash ^= u64::from(*byte);
                hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
            }
            hash
        }
        /// Every entry, in order, because **an entry is frozen once any store has run it** -- which
        /// is not the same as having shipped.
        ///
        /// Pinning the released prefix only, on the reasoning that an unreleased entry belongs to
        /// nobody, is not enough. It does not: a development store has run it, and `user_version`
        /// is a positional index, so removing an entry renumbers every entry after it and a store
        /// stamped between the hole and the new head skips a step it never ran while reporting a
        /// clean migration. That happened. `sessions_record_their_model_overrides` was deleted as
        /// "unreleased, therefore free", and a store at 4 silently lost
        /// `mcp_credentials_hold_every_kind`, then stamped itself current so nothing would revisit
        /// it. Every MCP connection failed with `no such table: mcp_credentials`.
        ///
        /// Still a **prefix** check, so appending stays legal and is the only legal move. Adding a
        /// migration means adding a line here, which is the point: it is a deliberate, reviewable
        /// act rather than a silent renumbering. If this fires for any other reason, append; never
        /// paste the new vector out of the failure, which re-freezes the edit alongside whatever
        /// was legitimately added and launders exactly what this guards.
        ///
        /// The values move together only when the digest itself changes, and then only once the
        /// last release's file is shown to digest the new way to the new values; the SQL entries
        /// keep theirs.
        const SHIPPED: &[(&str, u64)] = &[
            ("baseline_0_42", 9890918125805624612_u64),
            ("gates_become_kind_and_spec", 10824300382461519644_u64),
            ("sessions_name_their_provider", 17838913510850573512_u64),
            (
                "sessions_record_their_model_overrides",
                16447649218508969861_u64,
            ),
            ("mcp_credentials_hold_every_kind", 15819882144504089346_u64),
            ("scheduled_jobs_forget_isolation", 2924328199513258016_u64),
            (
                "sessions_forget_their_model_overrides",
                11650393866885008471_u64,
            ),
            (
                "mcp_credentials_exist_on_every_store",
                1218548169117643806_u64,
            ),
            (
                "background_tasks_announce_before_they_deliver",
                13677593927469062408_u64,
            ),
            ("prompt_history_is_in_the_ledger", 7340959758223132754_u64),
            ("sessions_record_their_profile", 4452082150572100278_u64),
            ("credentials_belong_to_accounts", 4645333150285749858_u64),
            ("sessions_carry_approvals", 9305602474708262108_u64),
            (
                "user_turns_carry_their_context_as_a_block",
                753895093100704199_u64,
            ),
            ("images_live_in_blobs", 8613966599644656087_u64),
            ("columns_follow_one_naming_rule", 6989040896223063432_u64),
            ("repair_rows_retag_their_thinking", 3721487409980884821_u64),
            (
                "root_rows_take_the_default_level_once_the_config_reads",
                14930254625248649959_u64,
            ),
            (
                "background_tasks_spell_canceled_with_one_l",
                10686117140380679488_u64,
            ),
            (
                "sessions_record_their_context_tokens",
                6060548574527943491_u64,
            ),
            ("names_follow_the_vocabulary", 7810525614731406363_u64),
            ("sessions_have_an_inbox", 5664388226393763354_u64),
            ("messages_are_indexed_by_kind", 3120448634739482323_u64),
            ("tool_use_blocks_call_tool_load", 1564862944052864466_u64),
            (
                "tool_calls_take_their_class_first_names",
                6168942621003956629_u64,
            ),
            (
                "gate_tools_take_their_class_first_names",
                4959369985507603683_u64,
            ),
            (
                "sessions_take_a_title_a_pin_and_a_search_index",
                4553256674406173219_u64,
            ),
            (
                "search_indexes_fold_every_diacritic",
                7730251297735454426_u64,
            ),
            ("sessions_number_their_turns", 5808736416454632722_u64),
            ("turns_are_rows", 15575599497470500669_u64),
            (
                "background_tasks_name_their_subagent",
                6141819771244746906_u64,
            ),
            (
                "boundaries_carry_a_checklist_snapshot",
                13167535928224751627_u64,
            ),
            (
                "tool_calls_take_their_checklist_names",
                6221659085346372509_u64,
            ),
            ("nudges_are_blocks", 8905212851839945928_u64),
            (
                "sessions_name_their_working_directory",
                16218093789996852617_u64,
            ),
            ("subagent_specs_name_their_network", 3915572646307258472_u64),
            (
                "inbox_items_fires_and_reports_are_blocks",
                5171122152059920151_u64,
            ),
            ("repairs_take_the_relayed_blocks", 8975702034087659152_u64),
            (
                "background_reports_name_only_their_tasks",
                13535459457406678923_u64,
            ),
            (
                "turns_record_why_they_were_canceled",
                12927975797737627528_u64,
            ),
            (
                "turns_record_the_profile_that_served_them",
                6987396903242226646_u64,
            ),
            (
                "inbox_items_remember_why_their_last_turn_failed",
                9697083894545299276_u64,
            ),
            (
                "inbox_items_record_errors_as_objects",
                9199573064185723127_u64,
            ),
            (
                "subagent_specs_name_their_allow_lists",
                7164776193585964014_u64,
            ),
            (
                "memories_carry_load_references_source_verification_and_expiry",
                7000727370084981065_u64,
            ),
            (
                "projects_are_rows_named_by_sessions_and_memories",
                17160008959945555_u64,
            ),
            (
                "compact_boundaries_record_their_compaction",
                14985646600417395900_u64,
            ),
            (
                "mcp_credentials_count_their_writes",
                5989719722207488857_u64,
            ),
            (
                "mcp_credentials_name_their_endpoint",
                10686759914084055085_u64,
            ),
            ("messages_record_unsigned_thinking", 5083750834782537321_u64),
            ("scheduled_jobs_name_their_zone", 11818223669390445530_u64),
            (
                "sealed_reasoning_names_its_endpoint",
                6113827880568241459_u64,
            ),
            (
                "messages_hold_invocations_and_resources",
                1827432928261299486_u64,
            ),
            (
                "messages_mark_the_copies_compactions_kept",
                2056776001206291594_u64,
            ),
            ("sessions_mark_an_unfinished_copy", 8368756446981473698_u64),
            (
                "tool_results_record_what_screens_draw",
                7203346369074214339_u64,
            ),
            (
                "compact_boundaries_record_their_checkpoint",
                14423921668058135046_u64,
            ),
            (
                "compact_boundaries_record_an_empty_checkpoint",
                11206217433122002708_u64,
            ),
            (
                "turns_record_their_permission_level",
                1862092677876982260_u64,
            ),
            (
                "compact_boundaries_record_their_written_summary",
                17212040837895353316_u64,
            ),
            ("recall_entries_take_their_name", 2132857182174405754_u64),
            (
                "kept_copies_say_where_they_were_said",
                7155948609130484468_u64,
            ),
            (
                "inbox_errors_name_their_type_under_meka_bot",
                5298058929951792361_u64,
            ),
            (
                "background_starts_record_their_task",
                1392066146600183403_u64,
            ),
            ("meka_s_own_content_is_typed", 17452181306727884340_u64),
            (
                "messages_record_what_a_reply_returned",
                9925406482029992082_u64,
            ),
            ("replies_are_recorded_as_returned", 3089291456316266763_u64),
            ("messages_keep_their_own_fields", 11616838473919552756_u64),
            (
                "sessions_record_the_tools_they_used",
                15382173615299672697_u64,
            ),
            (
                "compact_boundaries_record_whether_a_tail_was_asked_for",
                9052938040928972348_u64,
            ),
            (
                "compact_boundaries_count_a_lone_prompt_as_no_recent_turn",
                7542107224716512193_u64,
            ),
            (
                "turns_record_an_output_cap_too_large",
                9469365220726110664_u64,
            ),
            (
                "failures_keep_their_refusal_typed",
                10595463980612986822_u64,
            ),
            ("schedules_take_their_name", 3536161058682433172_u64),
            ("inbox_items_name_their_schedule", 5363837774328468658_u64),
        ];
        /// Every column-zero item of `production` that a step can name, by a call, as a value or
        /// as a constant it reads, whatever its visibility, with its text: an item the digest
        /// missed would be one a step could change without its digest moving.
        fn items_of(production: &str) -> std::collections::HashMap<&str, &str> {
            const OPENINGS: &[&str] = &[
                "fn ", "pub", "const ", "static ", "//", "#[", "struct ", "enum ", "impl ",
                "type ", "use ", "mod ", "}",
            ];
            let lines: Vec<(usize, &str)> = production
                .split_inclusive('\n')
                .scan(0, |offset, line| {
                    let start = *offset;
                    *offset += line.len();
                    Some((start, line))
                })
                .collect();
            let mut items = std::collections::HashMap::new();
            for (index, (start, line)) in lines.iter().enumerate() {
                let declared = ["pub(crate) ", "pub(super) ", ""]
                    .iter()
                    .find_map(|visibility| line.strip_prefix(visibility))
                    .and_then(|rest| {
                        ["fn ", "const ", "static "].iter().find_map(|keyword| {
                            rest.strip_prefix(keyword).map(|name| (*keyword, name))
                        })
                    });
                let Some((keyword, rest)) = declared else {
                    continue;
                };
                let name: &str = &rest[..rest
                    .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                    .unwrap_or(rest.len())];
                // A function runs to its column-zero brace, a constant to the next column-zero
                // line that opens an item or its comment.
                let end = lines
                    .iter()
                    .skip(index + 1)
                    .find(|(_, next)| {
                        if keyword == "fn " {
                            next.starts_with("}\n") || *next == "}"
                        } else {
                            OPENINGS.iter().any(|opening| next.starts_with(opening))
                        }
                    })
                    .map_or(production.len(), |(next_start, next)| {
                        if keyword == "fn " {
                            next_start + next.len()
                        } else {
                            *next_start
                        }
                    });
                items.entry(name).or_insert(&production[*start..end]);
            }
            // The ledger is digested entry by entry, and a step that reads it reads positions,
            // which an append does not move. The shape classifier and its table run once per store
            // ahead of the ledger and are edited by design when a step renames (AGENTS.md), so a
            // local that shares one of their names must not draw them into a step's digest.
            for machinery in ["MIGRATIONS", "classify_by_shape", "BASELINE_OBJECTS"] {
                items.remove(machinery);
            }
            items
        }
        /// The text of item `name` and, in name order, of every item its code names, recursively.
        /// What a Rust step does is its body and what it reaches, so both are what freezing it
        /// means; a shared helper that changes changes every step that reaches it, which is the
        /// signal. A name on a comment line is not followed: a step's comment may point at the
        /// shape classifier, whose rename edits AGENTS.md asks for.
        fn source_of(items: &std::collections::HashMap<&str, &str>, name: &str) -> String {
            let mut wanted = vec![name];
            let mut seen: Vec<&str> = Vec::new();
            while let Some(current) = wanted.pop() {
                if seen.contains(&current) {
                    continue;
                }
                let body = items
                    .get(current)
                    .unwrap_or_else(|| panic!("no column-zero `{current}` in migrations.rs"));
                // Only a line that is all comment is passed over: cutting a line at `//` would
                // also cut it inside a string, `"http://"`, and drop the names after it.
                let code = body
                    .lines()
                    .filter(|line| !line.trim_start().starts_with("//"));
                for ident in code
                    .flat_map(|line| line.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_')))
                {
                    if ident != current
                        && !seen.contains(&ident)
                        && let Some((known, _)) = items.get_key_value(ident)
                    {
                        wanted.push(known);
                    }
                }
                seen.push(current);
            }
            seen.sort_unstable();
            seen.iter()
                .filter_map(|name| items.get(name).copied())
                .collect::<Vec<_>>()
                .join("\n")
        }
        // A Windows checkout may carry CRLF line endings; the digest is of the text, not of how
        // git stored it, so every platform hashes the same bytes.
        let source = include_str!("migrations.rs").replace("\r\n", "\n");
        let production = source
            .split("\nmod tests {")
            .next()
            .expect("splitting always yields a first part");
        let items = items_of(production);
        let current: Vec<(&str, u64)> = MIGRATIONS
            .iter()
            .map(|migration| {
                let body = match &migration.step {
                    Step::Sql(sql) => digest(sql),
                    Step::Rust(_) | Step::Contextual(_) => {
                        digest(&source_of(&items, migration.name))
                    }
                };
                (migration.name, digest(migration.name) ^ body)
            })
            .collect();
        assert!(
            current.len() >= SHIPPED.len(),
            "a shipped migration was removed; the ledger is append-only"
        );
        assert_eq!(
            &current[..SHIPPED.len()],
            SHIPPED,
            "a shipped migration changed. Append a *new* migration instead of editing one users \
             have already run; do not repair this by pasting the current values over `SHIPPED`"
        );
    }

    /// Rule 2 from the module docs, enforced rather than remembered. A migration that reached for
    /// `Gate::spec` would keep passing every test in the suite and quietly start doing something
    /// else the day those types are refactored.
    ///
    /// `super::` is checked as well as `crate::`, and that is not belt-and-braces. This module is a
    /// child of `session`, so every item in Meka is reachable as `super::super::…`; a scan for
    /// `crate::` alone accepts `super::super::schedule::Gate::spec`, which is precisely the call
    /// the module docs single out as forbidden. Verified against the earlier form of this test,
    /// which passed it.
    ///
    /// Split on `mod tests` rather than on the first `#[cfg(test)]` for the same reason: that
    /// attribute also marks test-only helpers, and one placed above a migration would truncate the
    /// scanned region to nothing and pass vacuously.
    #[test]
    fn no_migration_calls_meka_s_own_code() {
        let source = include_str!("migrations.rs").replace("\r\n", "\n");
        // `"\nmod tests {"` rather than `"mod tests {"`: the module is declared at column zero, so
        // this cannot be truncated by a doc comment that happens to contain the literal. The
        // unanchored form could be, and the sanity check below would not have noticed, because it
        // anchors on a function that sits *above* where such a comment would go.
        let production = source
            .split("\nmod tests {")
            .next()
            .expect("splitting always yields a first part");
        assert!(
            production.contains("fn gates_become_kind_and_spec"),
            "the scanned region no longer covers the migrations, so this test proves nothing"
        );
        for line in production.lines() {
            let code = line.trim_start();
            if code.starts_with("//") || !(code.contains("crate::") || code.contains("super::")) {
                continue;
            }
            assert_eq!(
                code, "use crate::error::{MekaError, Result};",
                "a migration may not reach into Meka's own code, by any path; see the module docs"
            );
        }
    }

    fn plant_session(connection: &rusqlite::Connection, id: &str) {
        connection
            .execute(
                "INSERT INTO sessions (id, created_at, updated_at) VALUES (?1, 'now', 'now')",
                [id],
            )
            .expect("a session to carry forward");
    }

    fn plant_credential(connection: &rusqlite::Connection, profile: &str) {
        connection
            .execute(
                "INSERT INTO provider_credentials (profile, credentials_json, updated_at) \
                 VALUES (?1, '{}', 'now')",
                [profile],
            )
            .expect("a credential");
    }

    /// The profile a session's row names once the whole ledger has run.
    fn provider_of(connection: &rusqlite::Connection, id: &str) -> String {
        connection
            .query_row("SELECT profile FROM sessions WHERE id = ?1", [id], |row| {
                row.get(0)
            })
            .expect("the row survives")
    }

    /// The two 0.46 renames: a 0.45 row's `provider` is read back as `profile`, and the credential
    /// stored under `provider_credentials(profile)` as `account_credentials(account)`. A replay
    /// over the renamed store keeps what the row says and drops the column the frozen 0.44 step
    /// adds back, rather than failing or re-stamping.
    #[test]
    fn the_profile_and_account_renames_land_and_replay_as_a_no_op() {
        fn columns(connection: &rusqlite::Connection) -> Vec<String> {
            connection
                .prepare("SELECT name FROM pragma_table_info('sessions')")
                .expect("prepare")
                .query_map([], |row| row.get(0))
                .expect("query")
                .collect::<rusqlite::Result<_>>()
                .expect("rows")
        }
        fn accounts(connection: &rusqlite::Connection) -> Vec<String> {
            connection
                .prepare("SELECT account FROM account_credentials ORDER BY 1")
                .expect("the renamed table with its renamed column")
                .query_map([], |row| row.get(0))
                .expect("query")
                .collect::<rusqlite::Result<_>>()
                .expect("rows")
        }
        let mut connection = store_as_0_42_left_it();
        plant_session(&connection, "carried");
        plant_credential(&connection, "work");
        let first = plan(&connection).expect("classified");
        apply(&mut connection, first, &Context::adopting(Some("work"))).expect("migrated");

        assert!(
            columns(&connection)
                .iter()
                .any(|column| column == "profile")
        );
        assert!(
            !columns(&connection)
                .iter()
                .any(|column| column == "provider")
        );
        assert_eq!(provider_of(&connection, "carried"), "work");
        assert_eq!(accounts(&connection), vec!["work".to_string()]);

        connection
            .execute_batch("PRAGMA user_version = 0;")
            .expect("the round trip that drops the version");
        let replayed = plan(&connection).expect("classified by shape");
        apply(&mut connection, replayed, &Context::adopting(Some("other")))
            .expect("the replay must not fail");
        assert_eq!(
            provider_of(&connection, "carried"),
            "work",
            "the row keeps what it recorded"
        );
        assert!(
            !columns(&connection)
                .iter()
                .any(|column| column == "provider"),
            "the column the frozen step re-added is dropped again"
        );
        assert_eq!(accounts(&connection), vec!["work".to_string()]);
    }

    /// The ordinary upgrade: whatever the caller resolved is what existing sessions adopt.
    #[test]
    fn an_existing_session_adopts_the_resolved_default() {
        let mut connection = store_as_0_42_left_it();
        plant_session(&connection, "carried");
        let plan = plan(&connection).expect("classified");
        apply(&mut connection, plan, &Context::adopting(Some("work"))).expect("migrated");

        assert_eq!(provider_of(&connection, "carried"), "work");
    }

    /// With nothing resolved, one stored credential is the only evidence in the store about which
    /// profile ran these sessions, and it is better than admitting nothing.
    #[test]
    fn a_sole_credential_stands_in_when_no_default_resolves() {
        let mut connection = store_as_0_42_left_it();
        plant_session(&connection, "carried");
        plant_credential(&connection, "the-only-one");
        let plan = plan(&connection).expect("classified");
        apply(&mut connection, plan, &Context::default()).expect("migrated");

        assert_eq!(provider_of(&connection, "carried"), "the-only-one");
    }

    /// Two credentials say nothing about which ran any given session, so nothing is claimed. The
    /// empty value is not special-cased anywhere: it simply does not name a configured profile.
    #[test]
    fn two_credentials_are_not_guessed_between() {
        let mut connection = store_as_0_42_left_it();
        plant_session(&connection, "carried");
        plant_credential(&connection, "one");
        plant_credential(&connection, "two");
        let plan = plan(&connection).expect("classified");
        apply(&mut connection, plan, &Context::default()).expect("migrated");

        assert_eq!(
            provider_of(&connection, "carried"),
            "",
            "an ambiguous store is left saying nothing rather than guessing"
        );
    }

    /// The caller's answer beats the store's, because config is the current statement of intent and
    /// a credential can outlive the profile that used it.
    #[test]
    fn the_resolved_default_beats_a_sole_credential() {
        let mut connection = store_as_0_42_left_it();
        plant_session(&connection, "carried");
        plant_credential(&connection, "stale");
        let plan = plan(&connection).expect("classified");
        apply(&mut connection, plan, &Context::adopting(Some("current"))).expect("migrated");

        assert_eq!(provider_of(&connection, "carried"), "current");
    }

    /// Rule 3. A store that lost its `user_version` replays every step, and this one must not fail
    /// with `duplicate column name` nor overwrite a session that has since moved profile.
    #[test]
    fn a_replay_neither_fails_nor_rewrites_a_chosen_provider() {
        let mut connection = store_as_0_42_left_it();
        plant_session(&connection, "carried");
        let first = plan(&connection).expect("classified");
        apply(&mut connection, first, &Context::adopting(Some("first"))).expect("migrated");

        connection
            .execute(
                "UPDATE sessions SET profile = 'chosen' WHERE id = 'carried'",
                [],
            )
            .expect("the user repins it");
        connection
            .execute_batch("PRAGMA user_version = 0;")
            .expect("the round trip that drops the version");

        let replayed = plan(&connection).expect("classified by shape");
        apply(
            &mut connection,
            replayed,
            &Context::adopting(Some("second")),
        )
        .expect("the replay must not fail");

        assert_eq!(
            provider_of(&connection, "carried"),
            "chosen",
            "a replay only fills what is empty"
        );
    }

    /// The level a session's row records once the whole ledger has run, and its approvals switch.
    fn level_of(connection: &rusqlite::Connection, id: &str) -> (Option<String>, i64) {
        connection
            .query_row(
                "SELECT permission, approvals FROM sessions WHERE id = ?1",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("the row survives")
    }

    /// `ask` was "every call asks", which is `none` with the switch on; a row that recorded no
    /// level adopts the caller's default, and a sub-agent's row does not.
    #[test]
    fn an_ask_session_becomes_none_with_approvals_and_a_bare_row_adopts_the_default() {
        let mut connection = store_as_0_42_left_it();
        plant_session(&connection, "asked");
        plant_session(&connection, "bare");
        plant_session(&connection, "sub-agent");
        connection
            .execute_batch(
                "UPDATE sessions SET permission = 'ask' WHERE id = 'asked';
                 UPDATE sessions SET parent_session_id = 'bare' WHERE id = 'sub-agent';",
            )
            .expect("shape the rows");
        let first = plan(&connection).expect("classified");
        apply(
            &mut connection,
            first,
            &Context::adopting(Some("p")).starting_at("read"),
        )
        .expect("migrated");

        assert_eq!(
            level_of(&connection, "asked"),
            (Some("none".to_string()), 1)
        );
        assert_eq!(level_of(&connection, "bare"), (Some("read".to_string()), 0));
        assert_eq!(
            level_of(&connection, "sub-agent"),
            (None, 0),
            "a sub-agent's level travels in its spawn terms, not on the row"
        );

        // The user then moves the session, and the round trip that drops the version replays the
        // step over it.
        connection
            .execute_batch(
                "UPDATE sessions SET permission = 'unrestricted', approvals = 0 WHERE id = 'asked'",
            )
            .expect("the user repins it");
        connection
            .execute_batch("PRAGMA user_version = 0;")
            .expect("the round trip that drops the version");
        let replayed = plan(&connection).expect("classified by shape");
        apply(
            &mut connection,
            replayed,
            &Context::adopting(Some("p")).starting_at("workspace"),
        )
        .expect("the replay must not fail");
        assert_eq!(
            level_of(&connection, "asked"),
            (Some("unrestricted".to_string()), 0),
            "a replay only converts what is still in the old shape"
        );
        assert_eq!(level_of(&connection, "bare"), (Some("read".to_string()), 0));
    }

    /// A `repair` row's thinking blocks are retagged where `columns_follow_one_naming_rule` passed
    /// them over, the row decodes again through the store, and a replay rewrites nothing.
    ///
    /// Through `Store::open` and `load_events` rather than the transaction alone, because what the
    /// defect cost was the decode: a row that no longer parsed was dropped with a warning, and the
    /// conversation replayed the messages the repair had withdrawn.
    #[tokio::test]
    async fn a_repair_row_decodes_again_once_its_thinking_is_retagged() {
        use crate::conversation::{ContentBlock, Event, OpaqueReasoning};

        let directory = tempfile::tempdir().expect("a directory for the store");
        let path = directory.path().join("meka.db");
        let session = uuid::Uuid::new_v4().to_string();
        let repair = r#"{"Repair":{"replaced_count":2,"messages":[{"role":"assistant","content":[{"type":"thinking","thinking":"hmm","opaque":{"kind":"signed","signature":"SIG"}},{"type":"text","text":"hi"}]}]}}"#;
        // Already in the new shape, and a tool call whose arguments happen to look like one: both
        // are left byte for byte as they were.
        let retagged = r#"{"Repair":{"replaced_count":1,"messages":[{"role":"assistant","content":[{"type":"thinking","thinking":"s","opaque":{"type":"sealed","encrypted_content":"E"}}]}]}}"#;
        let arguments = r#"{"Repair":{"replaced_count":1,"messages":[{"role":"assistant","content":[{"type":"tool_use","id":"t1","name":"memory_write","input":{"opaque":{"kind":"signed"}}}]}]}}"#;
        {
            let mut connection = rusqlite::Connection::open(&path).expect("open");
            connection
                .execute_batch(BASELINE_0_42)
                .expect("the baseline builds");
            stopped_before(&mut connection, "repair_rows_retag_their_thinking");
            plant_session(&connection, &session);
            plant_message(&connection, &session, "repair", repair);
            plant_message(&connection, &session, "repair", retagged);
            plant_message(&connection, &session, "repair", arguments);
        }

        let store = crate::store::Store::open(
            Some(&path),
            &Context::default(),
            crate::clock::Clock::system(),
        )
        .await
        .expect("the store migrates on open");
        let events = store
            .load_events(session.parse().expect("a uuid"))
            .await
            .expect("load");
        let Some(Event::Repair {
            replaced_count: 2,
            messages,
        }) = events.first()
        else {
            panic!("the repair row must decode as the first event: {events:?}");
        };
        assert!(
            matches!(
                messages[0].content.first(),
                Some(ContentBlock::Thinking {
                    opaque: Some(OpaqueReasoning::Signed { signature }),
                    ..
                }) if signature == "SIG"
            ),
            "the repair's thinking block survives with its signature: {messages:?}"
        );
        assert_eq!(
            events.len(),
            3,
            "every repair row decodes, the two the step left alone included: {events:?}"
        );

        let mut connection = rusqlite::Connection::open(&path).expect("reopen");
        let after = stored_messages(&connection);
        // Untouched by the retag; the 0.87 step names the endpoint its sealed block came from,
        // none here, as it does for every sealed block written before it, and 0.92 records its
        // text as the summary part it was.
        assert_eq!(
            after[1].1,
            r#"{"Repair":{"replaced_count":1,"messages":[{"role":"assistant","content":[{"type":"thinking","opaque":{"type":"sealed","encrypted_content":"E","origin":null},"parts":[{"kind":"summary","text":"s"}]}]}]}}"#,
            "a row in the new shape is untouched"
        );
        assert_eq!(
            after[2].1, arguments,
            "a tool call's arguments are not a thinking block"
        );
        let transaction = connection.transaction().expect("transaction");
        repair_rows_retag_their_thinking(&transaction).expect("replay");
        transaction.commit().expect("commit");
        assert_eq!(
            stored_messages(&connection),
            after,
            "a replay finds nothing left in the old shape"
        );
    }

    /// 0.60 renames `load_tool` to `tool_load`, and the active tool set is recovered by scanning
    /// for that name, so a stored call under the old name is renamed where it is stored: in an
    /// assistant row's block list and inside a `repair` envelope alike. Prose that merely mentions
    /// the old name and a call whose arguments spell it are not calls and stay byte for byte; a
    /// second run finds nothing to do.
    #[tokio::test]
    async fn stored_load_tool_calls_are_renamed_once() {
        let directory = tempfile::tempdir().expect("a directory for the store");
        let path = directory.path().join("meka.db");
        let session = uuid::Uuid::new_v4().to_string();
        let call = r#"[{"type":"tool_use","id":"t1","name":"load_tool","input":{"name":"mcp__notion__search"}}]"#;
        let repair = r#"{"Repair":{"replaced_count":1,"messages":[{"role":"assistant","content":[{"type":"tool_use","id":"t2","name":"load_tool","input":{"name":"mcp__notion__fetch"}}]}]}}"#;
        let prose = r#"[{"type":"text","text":"call \"load_tool\" first"}]"#;
        let arguments = r#"[{"type":"tool_use","id":"t3","name":"memory_write","input":{"type":"tool_use","name":"load_tool"}}]"#;
        {
            let mut connection = rusqlite::Connection::open(&path).expect("open");
            connection
                .execute_batch(BASELINE_0_42)
                .expect("the baseline builds");
            stopped_before(&mut connection, "tool_use_blocks_call_tool_load");
            plant_session(&connection, &session);
            plant_message_of_kind(&connection, &session, "assistant", call);
            plant_message_of_kind(&connection, &session, "repair", repair);
            plant_message_of_kind(&connection, &session, "assistant", prose);
            plant_message_of_kind(&connection, &session, "assistant", arguments);
        }

        crate::store::Store::open(
            Some(&path),
            &Context::default(),
            crate::clock::Clock::system(),
        )
        .await
        .expect("the store migrates on open");

        let mut connection = rusqlite::Connection::open(&path).expect("reopen");
        let after = stored_messages(&connection);
        assert_eq!(after[0].1, call.replace("load_tool", "tool_load"));
        assert_eq!(after[1].1, repair.replace("load_tool", "tool_load"));
        assert_eq!(after[2].1, prose, "prose naming the old tool is not a call");
        assert_eq!(after[3].1, arguments, "a call's arguments are not a call");

        let transaction = connection.transaction().expect("transaction");
        tool_use_blocks_call_tool_load(&transaction).expect("a replay");
        transaction.commit().expect("commit");
        assert_eq!(
            stored_messages(&connection),
            after,
            "a second run changes nothing"
        );
    }

    fn plant_message(connection: &rusqlite::Connection, session: &str, role: &str, content: &str) {
        connection
            .execute(
                "INSERT INTO messages (session_id, role, content, created_at) \
                 VALUES (?1, ?2, ?3, 'now')",
                rusqlite::params![session, role, content],
            )
            .expect("a message to carry forward");
    }

    /// [`plant_message`] for a store past `columns_follow_one_naming_rule`, where the column is
    /// `kind`.
    /// 0.60 gives every built-in a `<noun>_<verb>` name and splits `todo` three ways. Every place
    /// the store holds a tool name is converted: calls in assistant rows and `repair` envelopes,
    /// `todo` calls by the shape of their arguments, the `denied_tools` of a sub-agent spec, and
    /// a finished task's tool. A call's arguments are not calls and stay; a second run changes
    /// nothing.
    #[tokio::test]
    async fn stored_calls_take_their_class_first_names() {
        let directory = tempfile::tempdir().expect("a directory for the store");
        let path = directory.path().join("meka.db");
        let session = uuid::Uuid::new_v4().to_string();
        let read = r#"[{"type":"tool_use","id":"a","name":"read_file","input":{"path":"x"}}]"#;
        let write =
            r#"[{"type":"tool_use","id":"b","name":"todo","input":{"title":"T","items":["x"]}}]"#;
        let edit =
            r#"[{"type":"tool_use","id":"c","name":"todo","input":{"set":{"1":"completed"}}}]"#;
        let look = r#"[{"type":"tool_use","id":"d","name":"todo","input":{}}]"#;
        let repair = r#"{"Repair":{"replaced_count":1,"messages":[{"role":"assistant","content":[{"type":"tool_use","id":"e","name":"execute_command","input":{"command":"ls"}}]}]}}"#;
        let arguments =
            r#"[{"type":"tool_use","id":"f","name":"tool_load","input":{"name":"read_file"}}]"#;
        let spec = r#"{"permission":"read","denied_tools":["write_file","todo","memory_read"]}"#;
        {
            let mut connection = rusqlite::Connection::open(&path).expect("open");
            connection
                .execute_batch(BASELINE_0_42)
                .expect("the baseline builds");
            stopped_before(&mut connection, "tool_calls_take_their_class_first_names");
            plant_session(&connection, &session);
            for content in [read, write, edit, look, arguments] {
                plant_message_of_kind(&connection, &session, "assistant", content);
            }
            plant_message_of_kind(&connection, &session, "repair", repair);
            connection
                .execute(
                    "UPDATE sessions SET subagent_spec_json = ?1 WHERE id = ?2",
                    rusqlite::params![spec, session],
                )
                .expect("a spec");
            connection
                .execute(
                    "INSERT INTO background_tasks \
                         (id, session_id, tool, label, status, started_at) \
                     VALUES ('task', ?1, 'execute_command', 'l', 'completed', 'now')",
                    [&session],
                )
                .expect("a task");
        }

        crate::store::Store::open(
            Some(&path),
            &Context::default(),
            crate::clock::Clock::system(),
        )
        .await
        .expect("the store migrates on open");

        let mut connection = rusqlite::Connection::open(&path).expect("reopen");
        let after = stored_messages(&connection);
        assert_eq!(after[0].1, read.replace("read_file", "file_read"));
        // The ledger runs to its head: the 0.60 split lands the three todo names, and the 0.70
        // rename takes them on to the checklist names, the input left as the model wrote it.
        assert_eq!(after[1].1, write.replace("\"todo\"", "\"checklist_add\""));
        assert_eq!(after[2].1, edit.replace("\"todo\"", "\"checklist_edit\""));
        assert_eq!(after[3].1, look.replace("\"todo\"", "\"checklist_read\""));
        assert_eq!(after[4].1, arguments, "a call's arguments are not a call");
        assert_eq!(
            after[5].1,
            repair.replace("execute_command", "shell_execute")
        );
        let spec_after: String = connection
            .query_row(
                "SELECT subagent_spec_json FROM sessions WHERE id = ?1",
                [&session],
                |row| row.get(0),
            )
            .expect("the spec");
        assert_eq!(
            spec_after,
            r#"{"permission":"read","denied_tools":["file_write","checklist_edit","checklist_read","checklist_add","memory_read"],"network":"host","allowed_servers":null,"allowed_tools":null}"#
        );
        let task_tool: String = connection
            .query_row(
                "SELECT tool FROM background_tasks WHERE id = 'task'",
                [],
                |row| row.get(0),
            )
            .expect("the task");
        assert_eq!(task_tool, "shell_execute");

        let transaction = connection.transaction().expect("transaction");
        tool_calls_take_their_class_first_names(&transaction).expect("a replay");
        transaction.commit().expect("commit");
        assert_eq!(
            stored_messages(&connection),
            after,
            "a second run changes nothing"
        );
    }

    /// A gate that calls a built-in by name is the one place outside the conversation a stored
    /// tool name decides behavior: the scheduler withholds a job whose gate names no tool. The
    /// tool gate takes the 0.60 name, a shell gate is left byte for byte, and a second run
    /// changes nothing.
    #[tokio::test]
    async fn stored_gates_name_their_tools_class_first() {
        let directory = tempfile::tempdir().expect("a directory for the store");
        let path = directory.path().join("meka.db");
        let session = uuid::Uuid::new_v4().to_string();
        let watcher = r#"{"tool":{"name":"read_file","arguments":{"path":"x"}},"when":"changed"}"#;
        let shell = r#"{"shell":{"command":"gh pr checks"},"when":"changed"}"#;
        {
            let mut connection = rusqlite::Connection::open(&path).expect("open");
            connection
                .execute_batch(BASELINE_0_42)
                .expect("the baseline builds");
            stopped_before(&mut connection, "gate_tools_take_their_class_first_names");
            plant_session(&connection, &session);
            for (id, kind, spec) in [("watch", "tool", watcher), ("checks", "shell", shell)] {
                connection
                    .execute(
                        "INSERT INTO scheduled_jobs (id, session_id, kind, spec, prompt, \
                             gate_kind, gate_spec_json, created_at, next_fire_at) \
                         VALUES (?1, ?2, 'every', '6h', 'p', ?3, ?4, 'now', 'later')",
                        rusqlite::params![id, session, kind, spec],
                    )
                    .expect("a gated job");
            }
        }

        crate::store::Store::open(
            Some(&path),
            &Context::default(),
            crate::clock::Clock::system(),
        )
        .await
        .expect("the store migrates on open");

        let mut connection = rusqlite::Connection::open(&path).expect("reopen");
        let gates = |connection: &rusqlite::Connection| -> Vec<(String, String)> {
            let mut statement = connection
                .prepare("SELECT id, gate_spec_json FROM schedules ORDER BY id")
                .expect("prepare");
            statement
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
                .expect("query")
                .collect::<rusqlite::Result<_>>()
                .expect("rows")
        };
        let after = gates(&connection);
        assert_eq!(after[0], ("checks".to_string(), shell.to_string()));
        assert_eq!(
            after[1],
            (
                "watch".to_string(),
                watcher.replace("read_file", "file_read")
            )
        );

        let transaction = connection.transaction().expect("transaction");
        gate_tools_take_their_class_first_names(&transaction).expect("a replay");
        transaction.commit().expect("commit");
        assert_eq!(gates(&connection), after, "a second run changes nothing");
    }

    /// The archive door hands an older archive here and reads the answer: a 0.59 archive, whose
    /// tool names are 0.60's concern, comes back in the current shape with every call, and the
    /// `denied_tools` of its sub-agent spec, under the current names, and nothing past the door
    /// sees an old one. Driven through the door itself, since that is the path an import takes.
    #[test]
    fn a_previous_archive_is_brought_forward_at_the_door() {
        use crate::{
            conversation::{ContentBlock, Event},
            store::export::{SESSION_EXPORT_FORMAT_VERSION, parse_session_export},
        };

        let archive = serde_json::json!({
            "format_version": 3,
            "meka_version": "0.59.0",
            "exported_at": "now",
            "root_session_id": "11111111-1111-4111-8111-111111111111",
            "sessions": [{
                "id": "11111111-1111-4111-8111-111111111111",
                "parent_id": null,
                "created_at": "2020-01-01T00:00:00Z",
                "updated_at": "2020-01-01T00:00:00Z",
                "cwd": null,
                "permission": "read",
                "capabilities_json": null,
                "profile": "work",
                "subagent_spec_json": "{\"permission\":\"read\",\"denied_tools\":[\"write_file\",\"todo\"]}",
                "stats": crate::stats::SessionStatsSnapshot::default(),
                "events": [{
                    "at": "2020-01-01T00:00:00Z",
                    "event": {"Append": {"role": "assistant", "content": [
                        {"type": "tool_use", "id": "t1", "name": "load_tool",
                         "input": {"name": "mcp__notion__search"}},
                        {"type": "tool_use", "id": "t2", "name": "read_file",
                         "input": {"path": "x"}},
                        {"type": "tool_use", "id": "t3", "name": "todo",
                         "input": {"set": {"1": "completed"}}},
                    ]}},
                }],
                "scratchpad_entries": {},
            }],
        });
        let export = parse_session_export(archive.to_string().as_bytes())
            .expect("an older archive is brought forward rather than refused");
        assert_eq!(export.format_version, SESSION_EXPORT_FORMAT_VERSION);
        let Event::Append(message) = &export.sessions[0].events[0].event else {
            panic!("the event survives conversion");
        };
        let names: Vec<&str> = message
            .content
            .iter()
            .filter_map(|block| match block {
                ContentBlock::ToolUse { name, .. } => Some(name.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(names, ["tool_load", "file_read", "checklist_edit"]);
        assert_eq!(
            export.sessions[0].subagent_spec_json.as_deref(),
            Some(
                r#"{"permission":"read","denied_tools":["file_write","checklist_edit","checklist_read","checklist_add"],"network":"host","allowed_servers":null,"allowed_tools":null}"#
            )
        );
        // And the fields 0.59 never wrote arrive with what their absence meant.
        assert!(export.blobs.is_empty());
        assert!(!export.sessions[0].approvals);
        assert!(
            export.sessions[0]
                .additional_workspace_directories
                .is_empty()
        );
        assert_eq!(
            export.sessions[0].profile, "work",
            "a field written is kept"
        );
    }

    /// An archive 0.60 through 0.64 wrote may lack the fields those releases added without a
    /// version bump. Brought forward, it carries every one with the value its absence meant, a
    /// field it did write is kept as written, and a second pass over the result changes nothing
    /// but the version, which it already has.
    #[test]
    fn a_0_64_archive_takes_the_fields_it_never_wrote_at_the_door() {
        use crate::store::export::{SESSION_EXPORT_FORMAT_VERSION, parse_session_export};

        let archive = serde_json::json!({
            "format_version": 4,
            "meka_version": "0.64.0",
            "exported_at": "now",
            "root_session_id": "11111111-1111-4111-8111-111111111111",
            "sessions": [{
                "id": "11111111-1111-4111-8111-111111111111",
                "parent_id": null,
                "created_at": "2020-01-01T00:00:00Z",
                "updated_at": "2020-01-01T00:00:00Z",
                "cwd": null,
                "permission": "read",
                "capabilities_json": null,
                "stats": crate::stats::SessionStatsSnapshot::default(),
                "events": [],
                "scratchpad_entries": {},
            }],
        });
        let export = parse_session_export(archive.to_string().as_bytes())
            .expect("an archive lacking the fields is brought forward rather than refused");
        assert_eq!(export.format_version, SESSION_EXPORT_FORMAT_VERSION);
        assert!(export.blobs.is_empty());
        let session = &export.sessions[0];
        assert!(!session.approvals);
        assert!(session.additional_workspace_directories.is_empty());
        assert!(session.subagent_spec_json.is_none());
        assert_eq!(session.profile, "");

        let mut written = archive.clone();
        written["sessions"][0]["profile"] = "work".into();
        written["sessions"][0]["approvals"] = true.into();
        let export = parse_session_export(written.to_string().as_bytes()).expect("brought forward");
        assert_eq!(export.sessions[0].profile, "work");
        assert!(export.sessions[0].approvals);

        let current = u64::from(SESSION_EXPORT_FORMAT_VERSION);
        let mut document = archive;
        assert!(bring_archive_forward(&mut document, current));
        let once = document.clone();
        document["format_version"] = 4.into();
        assert!(bring_archive_forward(&mut document, current));
        assert_eq!(
            document, once,
            "a replay over a converted archive is a no-op"
        );
    }

    /// The one place that decides which sessions number their turns: a row with turns behind it
    /// takes `NULL`, a row without takes zero, and a replay changes neither.
    #[test]
    fn a_session_with_turns_behind_it_numbers_nothing_and_an_empty_one_numbers_from_zero() {
        let mut connection = store_as_0_42_left_it();
        plant_session(&connection, "old");
        plant_session(&connection, "empty");
        connection
            .execute("UPDATE sessions SET stat_turns = 3 WHERE id = 'old'", [])
            .expect("turns behind it");
        let plan = plan(&connection).expect("plan");
        apply(&mut connection, plan, &Context::default()).expect("apply");
        fn position(connection: &rusqlite::Connection, id: &str) -> (Option<i64>, Option<i64>) {
            connection
                .query_row(
                    "SELECT prompt_index, turn_index FROM sessions WHERE id = ?1",
                    [id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .expect("row")
        }
        assert_eq!(position(&connection, "old"), (None, None));
        assert_eq!(position(&connection, "empty"), (Some(0), Some(0)));
        // A row inserted afterwards numbers from zero without anyone saying so.
        plant_session(&connection, "new");
        assert_eq!(position(&connection, "new"), (Some(0), Some(0)));
        // A replay over settled rows changes nothing, whatever the counters say by then.
        connection
            .execute("UPDATE sessions SET turns = 2 WHERE id = 'new'", [])
            .expect("a turn since");
        let transaction = connection.transaction().expect("transaction");
        sessions_number_their_turns(&transaction).expect("replay");
        transaction.commit().expect("commit");
        assert_eq!(position(&connection, "old"), (None, None));
        assert_eq!(position(&connection, "new"), (Some(0), Some(0)));
    }

    /// A 0.66 archive's stats take the position by the same rule, and a converted one is kept.
    #[test]
    fn a_format_5_archive_takes_a_turn_position_by_its_turns() {
        let session = |id: &str, turns: u64| {
            serde_json::json!({
                "id": id,
                "parent_id": null,
                "created_at": "2020-01-01T00:00:00Z",
                "updated_at": "2020-01-01T00:00:00Z",
                "cwd": null,
                "permission": "read",
                "capabilities_json": null,
                "approvals": false,
                "additional_roots": [],
                "subagent_spec_json": null,
                "profile": "work",
                "stats": {
                    "turns": turns,
                    "input_tokens": 0,
                    "output_tokens": 0,
                    "cache_creation_input_tokens": 0,
                    "cache_read_input_tokens": 0,
                    "redactions": 0,
                    "redacted_images": 0,
                    "redacted_bytes": 0,
                },
                "events": [],
                "scratchpad_entries": {},
            })
        };
        let mut document = serde_json::json!({
            "format_version": 5,
            "meka_version": "0.66.0",
            "exported_at": "now",
            "root_session_id": "11111111-1111-4111-8111-111111111111",
            "blobs": [],
            "sessions": [
                session("11111111-1111-4111-8111-111111111111", 3),
                session("22222222-2222-4222-8222-222222222222", 0),
            ],
        });
        let current = u64::from(crate::store::export::SESSION_EXPORT_FORMAT_VERSION);
        assert!(bring_archive_forward(&mut document, current));
        assert_eq!(
            document["sessions"][0]["stats"]["turn_position"],
            serde_json::Value::Null
        );
        assert_eq!(
            document["sessions"][1]["stats"]["turn_position"],
            serde_json::json!({"prompt_index": 0, "turn_index": 0})
        );
        let once = document.clone();
        document["format_version"] = 5.into();
        assert!(bring_archive_forward(&mut document, current));
        assert_eq!(document, once, "a replay is a no-op");
        let export = crate::store::export::parse_session_export(once.to_string().as_bytes())
            .expect("a converted archive reads");
        assert_eq!(export.sessions[0].stats.turn_position, None);
        assert_eq!(
            export.sessions[1].stats.turn_position,
            Some(crate::stats::TurnPosition::default())
        );
    }

    /// A 0.67 to 0.69 archive carries no turns: each session takes an empty list and each event
    /// names none, so the import writes the rows a migrated store of that age holds.
    #[test]
    fn a_format_6_archive_takes_the_turns_it_never_wrote() {
        let mut document = serde_json::json!({
            "format_version": 6,
            "meka_version": "0.69.0",
            "exported_at": "now",
            "root_session_id": "11111111-1111-4111-8111-111111111111",
            "blobs": [],
            "sessions": [{
                "id": "11111111-1111-4111-8111-111111111111",
                "parent_id": null,
                "created_at": "2020-01-01T00:00:00Z",
                "updated_at": "2020-01-01T00:00:00Z",
                "cwd": null,
                "permission": "read",
                "capabilities_json": null,
                "approvals": false,
                "additional_roots": [],
                "subagent_spec_json": null,
                "profile": "work",
                "stats": {
                    "turns": 1,
                    "input_tokens": 0,
                    "output_tokens": 0,
                    "cache_creation_input_tokens": 0,
                    "cache_read_input_tokens": 0,
                    "redactions": 0,
                    "redacted_images": 0,
                    "redacted_bytes": 0,
                    "turn_position": null,
                },
                "events": [{
                    "at": "2020-01-01T00:00:00Z",
                    "event": {"Append": {"role": "user", "content": [{"type": "text", "text": "hi"}]}},
                }],
                "scratchpad_entries": {},
            }],
        });
        let current = u64::from(crate::store::export::SESSION_EXPORT_FORMAT_VERSION);
        assert!(bring_archive_forward(&mut document, current));
        assert_eq!(document["sessions"][0]["turns"], serde_json::json!([]));
        assert_eq!(
            document["sessions"][0]["events"][0]["turn_id"],
            serde_json::Value::Null
        );
        let once = document.clone();
        document["format_version"] = 6.into();
        assert!(bring_archive_forward(&mut document, current));
        assert_eq!(document, once, "a replay is a no-op");
        let export = crate::store::export::parse_session_export(once.to_string().as_bytes())
            .expect("a converted archive reads");
        assert!(export.sessions[0].turns.is_empty());
        assert_eq!(export.sessions[0].events[0].turn_id, None);
    }

    /// A nudge an older build wrote as a `user` row of text becomes a `user_blocks` row holding
    /// the nudge's block, by its kind; the person's rows and a row already converted are left
    /// alone, so a replay changes nothing.
    #[tokio::test]
    async fn nudge_rows_become_blocks_and_the_persons_rows_do_not() {
        let directory = tempfile::tempdir().expect("a directory for the store");
        let path = directory.path().join("meka.db");
        let session = uuid::Uuid::new_v4().to_string();
        let checklist_nudge = "[Checklist: items are still open, so this turn is not over.]\n\n\
                               Open:\n- [ ] 1 a\n";
        {
            let mut connection = rusqlite::Connection::open(&path).expect("open");
            connection
                .execute_batch(BASELINE_0_42)
                .expect("the baseline builds");
            stopped_before(&mut connection, "nudges_are_blocks");
            plant_session(&connection, &session);
            plant_message_of_kind(&connection, &session, "user", "a person's words");
            plant_message_of_kind(&connection, &session, "user", THINKING_ONLY_NUDGE_0_70);
            plant_message_of_kind(&connection, &session, "user", checklist_nudge);
            plant_message_of_kind(
                &connection,
                &session,
                "user",
                "[Checklist: a person who typed this] is not a nudge",
            );
        }

        crate::store::Store::open(
            Some(&path),
            &Context::default(),
            crate::clock::Clock::system(),
        )
        .await
        .expect("the store migrates on open");

        let mut connection = rusqlite::Connection::open(&path).expect("reopen");
        let after = stored_messages(&connection);
        assert_eq!(
            after[0],
            (
                "user_blocks".to_string(),
                r#"[{"type":"text","text":"a person's words"}]"#.to_string()
            )
        );
        assert_eq!(after[1].0, "user_blocks");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&after[1].1).expect("json"),
            serde_json::json!([{
                "type": "nudge", "kind": "visible_reply", "text": THINKING_ONLY_NUDGE_0_70
            }])
        );
        assert_eq!(after[2].0, "user_blocks");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&after[2].1).expect("json"),
            serde_json::json!([{"type": "nudge", "kind": "checklist", "text": checklist_nudge}])
        );
        assert_eq!(
            after[3].0, "user_blocks",
            "words that open like a nudge were a nudge when written as one row of text, which \
             only the loop wrote"
        );
        let blocks: Vec<crate::conversation::ContentBlock> =
            serde_json::from_str(&after[2].1).expect("the row decodes under the current shape");
        assert!(matches!(blocks.as_slice(), [
            crate::conversation::ContentBlock::Nudge {
                kind: crate::conversation::NudgeKind::Checklist,
                ..
            }
        ]));

        let transaction = connection.transaction().expect("begin");
        nudges_are_blocks(&transaction).expect("a replay");
        transaction.commit().expect("commit");
        assert_eq!(
            stored_messages(&connection),
            after,
            "a replay changes nothing"
        );
    }

    /// Words that open the way Meka's own text did before 0.76 typed it are a person's in an
    /// archive written since, and stay as typed: only the formats that held the old shape are read
    /// by its opening words.
    #[test]
    fn a_later_archive_keeps_a_person_s_words_that_open_like_an_old_header() {
        let mut document = serde_json::json!({
            "format_version": ARCHIVE_FORMAT_0_85,
            "meka_version": "0.85.0",
            "exported_at": "now",
            "root_session_id": "11111111-1111-4111-8111-111111111111",
            "blobs": [],
            "sessions": [{
                "id": "11111111-1111-4111-8111-111111111111",
                "parent_id": null,
                "events": [
                    {
                        "at": "2020-01-01T00:00:00Z",
                        "turn_id": null,
                        "event": {"Append": {"role": "user", "content": [
                            {"type": "text", "text": "[Message from Alice, arrived Monday]\nhi"}
                        ]}},
                    },
                    {
                        "at": "2020-01-01T00:00:00Z",
                        "turn_id": null,
                        "event": {"Append": {"role": "user", "content": [
                            {"type": "text", "text": "[Checklist: items are still open, so this turn is not over.]"}
                        ]}},
                    }
                ],
            }],
        });
        let current = u64::from(crate::store::export::SESSION_EXPORT_FORMAT_VERSION);
        assert!(bring_archive_forward(&mut document, current));
        let events = &document["sessions"][0]["events"];
        assert_eq!(events[0]["event"]["Append"]["content"][0]["type"], "text");
        assert_eq!(events[1]["event"]["Append"]["content"][0]["type"], "text");
    }

    /// An archive from the builds that wrote a nudge as text takes the nudge's block on import.
    #[test]
    fn a_format_8_archive_takes_the_nudges_block() {
        let mut document = serde_json::json!({
            "format_version": 8,
            "meka_version": "0.70.0-dev",
            "exported_at": "now",
            "root_session_id": "11111111-1111-4111-8111-111111111111",
            "blobs": [],
            "sessions": [{
                "id": "11111111-1111-4111-8111-111111111111",
                "parent_id": null,
                "created_at": "2020-01-01T00:00:00Z",
                "updated_at": "2020-01-01T00:00:00Z",
                "cwd": null,
                "permission": "read",
                "capabilities_json": null,
                "approvals": false,
                "additional_roots": [],
                "subagent_spec_json": null,
                "profile": "work",
                "stats": {
                    "turns": 1,
                    "input_tokens": 0,
                    "output_tokens": 0,
                    "cache_creation_input_tokens": 0,
                    "cache_read_input_tokens": 0,
                    "redactions": 0,
                    "redacted_images": 0,
                    "redacted_bytes": 0,
                    "turn_position": null,
                },
                "turns": [],
                "events": [
                    {
                        "at": "2020-01-01T00:00:00Z",
                        "turn_id": null,
                        "event": {"Append": {"role": "user", "content": [
                            {"type": "text", "text": "plan it"}
                        ]}},
                    },
                    {
                        "at": "2020-01-01T00:00:00Z",
                        "turn_id": null,
                        "event": {"Append": {"role": "user", "content": [
                            {"type": "text", "text": "[Checklist: items are still open, so this turn is not over.]"}
                        ]}},
                    },
                    {
                        "at": "2020-01-01T00:00:00Z",
                        "turn_id": null,
                        "event": {"Append": {"role": "user", "content": [
                            {"type": "text", "text": THINKING_ONLY_NUDGE_0_70}
                        ]}},
                    }
                ],
                "scratchpad_entries": {},
            }],
        });
        let current = u64::from(crate::store::export::SESSION_EXPORT_FORMAT_VERSION);
        assert!(bring_archive_forward(&mut document, current));
        let events = &document["sessions"][0]["events"];
        assert_eq!(events[0]["event"]["Append"]["content"][0]["type"], "text");
        assert_eq!(events[1]["event"]["Append"]["content"][0]["type"], "nudge");
        assert_eq!(
            events[1]["event"]["Append"]["content"][0]["kind"],
            "checklist"
        );
        assert_eq!(
            events[2]["event"]["Append"]["content"][0]["kind"],
            "visible_reply"
        );
        let export = crate::store::export::parse_session_export(
            serde_json::to_string(&document).expect("json").as_bytes(),
        )
        .expect("the converted archive parses under the current shape");
        assert!(matches!(
            &export.sessions[0].events[1].event,
            crate::conversation::Event::Append(message) if message.is_nudge()
        ));
    }

    /// A boundary row written before the checklist was recorded takes an empty one, so the row
    /// still decodes under the current shape, and keeps what it did carry. A row that carries one
    /// is left alone, which is what makes the step safe to run twice.
    #[tokio::test]
    async fn boundary_rows_take_the_checklist_they_never_recorded() {
        let directory = tempfile::tempdir().expect("a directory for the store");
        let path = directory.path().join("meka.db");
        let session = uuid::Uuid::new_v4().to_string();
        let boundary = r#"{"CompactBoundary":{"summary":{"role":"user","content":[{"type":"text","text":"[summary]"}]},"replaced_count":2,"loaded_tools_snapshot":["web_fetch"]}}"#;
        {
            let mut connection = rusqlite::Connection::open(&path).expect("open");
            connection
                .execute_batch(BASELINE_0_42)
                .expect("the baseline builds");
            stopped_before(&mut connection, "boundaries_carry_a_checklist_snapshot");
            plant_session(&connection, &session);
            plant_message_of_kind(&connection, &session, "compact_boundary", boundary);
        }

        crate::store::Store::open(
            Some(&path),
            &Context::default(),
            crate::clock::Clock::system(),
        )
        .await
        .expect("the store migrates on open");

        let mut connection = rusqlite::Connection::open(&path).expect("reopen");
        let after = stored_messages(&connection);
        let value: serde_json::Value = serde_json::from_str(&after[0].1).expect("json");
        assert_eq!(
            value["CompactBoundary"]["checklist_snapshot"],
            serde_json::json!({"next_id": 1, "items": []})
        );
        assert_eq!(
            value["CompactBoundary"]["loaded_tools_snapshot"],
            serde_json::json!(["web_fetch"])
        );
        let event: crate::conversation::Event =
            serde_json::from_str(&after[0].1).expect("the row decodes under the current shape");
        assert!(matches!(
            event,
            crate::conversation::Event::CompactBoundary { .. }
        ));

        let transaction = connection.transaction().expect("begin");
        boundaries_carry_a_checklist_snapshot(&transaction).expect("a replay");
        transaction.commit().expect("commit");
        assert_eq!(
            stored_messages(&connection)[0].1,
            after[0].1,
            "a replay changes nothing"
        );
    }

    /// A format-7 archive, the one 0.70's development builds wrote, takes the checklist tools'
    /// names in its calls and its specs and an empty checklist on each boundary, and reads.
    #[test]
    fn a_format_7_archive_takes_the_checklist_names_and_the_snapshot_it_never_wrote() {
        let mut document = serde_json::json!({
            "format_version": 7,
            "meka_version": "0.70.0-dev",
            "exported_at": "now",
            "root_session_id": "11111111-1111-4111-8111-111111111111",
            "blobs": [],
            "sessions": [{
                "id": "11111111-1111-4111-8111-111111111111",
                "parent_id": null,
                "created_at": "2020-01-01T00:00:00Z",
                "updated_at": "2020-01-01T00:00:00Z",
                "cwd": null,
                "permission": "read",
                "capabilities_json": null,
                "approvals": false,
                "additional_roots": [],
                "subagent_spec_json": "{\"permission\":\"read\",\"denied_tools\":[\"todo_read\",\"mcp__x__todo_read\"]}",
                "profile": "work",
                "stats": {
                    "turns": 1,
                    "input_tokens": 0,
                    "output_tokens": 0,
                    "cache_creation_input_tokens": 0,
                    "cache_read_input_tokens": 0,
                    "redactions": 0,
                    "redacted_images": 0,
                    "redacted_bytes": 0,
                    "turn_position": null,
                },
                "turns": [],
                "events": [
                    {
                        "at": "2020-01-01T00:00:00Z",
                        "turn_id": null,
                        "event": {"Append": {"role": "assistant", "content": [
                            {"type": "tool_use", "id": "a", "name": "todo_write",
                             "input": {"title": "T", "items": ["x"]}}
                        ]}},
                    },
                    {
                        "at": "2020-01-01T00:00:00Z",
                        "turn_id": null,
                        "event": {"CompactBoundary": {
                            "summary": {"role": "user", "content": [{"type": "text", "text": "[summary]"}]},
                            "replaced_count": 1,
                            "loaded_tools_snapshot": []
                        }},
                    }
                ],
                "scratchpad_entries": {},
            }],
        });
        let current = u64::from(crate::store::export::SESSION_EXPORT_FORMAT_VERSION);
        assert!(bring_archive_forward(&mut document, current));
        let session = &document["sessions"][0];
        assert_eq!(
            session["events"][0]["event"]["Append"]["content"][0]["name"],
            "checklist_add"
        );
        assert_eq!(
            session["events"][0]["event"]["Append"]["content"][0]["input"],
            serde_json::json!({"title": "T", "items": ["x"]}),
            "the input is the model's words"
        );
        assert_eq!(
            session["events"][1]["event"]["CompactBoundary"]["checklist_snapshot"],
            serde_json::json!({"next_id": 1, "items": []})
        );
        assert_eq!(
            session["subagent_spec_json"],
            "{\"permission\":\"read\",\"denied_tools\":[\"checklist_read\",\"mcp__x__todo_read\"],\"network\":\"host\",\"allowed_servers\":null,\"allowed_tools\":null}",
            "a name is matched whole"
        );
        let once = document.clone();
        document["format_version"] = 7.into();
        assert!(bring_archive_forward(&mut document, current));
        assert_eq!(document, once, "a replay is a no-op");
        let export = crate::store::export::parse_session_export(once.to_string().as_bytes())
            .expect("a converted archive reads");
        assert!(matches!(
            export.sessions[0].events[1].event,
            crate::conversation::Event::CompactBoundary { .. }
        ));
    }

    fn plant_message_of_kind(
        connection: &rusqlite::Connection,
        session: &str,
        kind: &str,
        content: &str,
    ) {
        connection
            .execute(
                "INSERT INTO messages (session_id, kind, content, created_at) \
                 VALUES (?1, ?2, ?3, 'now')",
                rusqlite::params![session, kind, content],
            )
            .expect("a message to carry forward");
    }

    /// Every stored user message, as `(kind, content)`, oldest first.
    fn stored_messages(connection: &rusqlite::Connection) -> Vec<(String, String)> {
        let mut statement = connection
            .prepare("SELECT kind, content FROM messages ORDER BY id ASC")
            .expect("prepare");
        statement
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .expect("query")
            .collect::<rusqlite::Result<_>>()
            .expect("rows")
    }

    /// The inline preamble a 0.45 turn stored becomes a `turn_context` block ahead of the words,
    /// on a plain-text row and on one that already carried blocks; a row without the preamble and a
    /// converted row are left alone, so the replay is a no-op.
    #[test]
    fn a_stored_turn_s_preamble_becomes_its_own_block() {
        let mut connection = store_as_0_42_left_it();
        plant_session(&connection, "s");
        plant_message(
            &connection,
            "s",
            "user",
            "<context>\n[Permission context]\nCurrent permission level: read\n</context>\n\nhello \
             world",
        );
        plant_message(
            &connection,
            "s",
            "user_blocks",
            "[{\"type\":\"text\",\"text\":\"<context>\\nx\\n</context>\\n\\nwith image\"},\
             {\"type\":\"image\",\"source\":{\"type\":\"base64\",\"media_type\":\"image/png\",\
             \"data\":\"QUJD\"}}]",
        );
        plant_message(&connection, "s", "user", "plain words");
        plant_message(
            &connection,
            "s",
            "user",
            "<context>\nonly context\n</context>\n\n",
        );
        let first = plan(&connection).expect("classified");
        apply(&mut connection, first, &Context::adopting(Some("p"))).expect("migrated");

        let after = stored_messages(&connection);
        let expected = vec![
            (
                "user_blocks".to_string(),
                "[{\"type\":\"turn_context\",\"text\":\"<context>\\n[Permission context]\\nCurrent \
                 permission level: read\\n</context>\"},{\"type\":\"text\",\"text\":\"hello world\"}]"
                    .to_string(),
            ),
            (
                "user_blocks".to_string(),
                // The image goes on to `images_live_in_blobs`, which is why the bytes ("ABC") are
                // a reference here rather than the payload the row was planted with.
                "[{\"type\":\"turn_context\",\"text\":\"<context>\\nx\\n</context>\"},{\"type\":\
                 \"text\",\"text\":\"with image\"},{\"type\":\"image\",\"source\":{\"type\":\
                 \"blob\",\"hash\":\"b5d4045c3f466fa91fe2cc6abe79232a1a57cdf104f7a26e716e0a1e2789df78\",\
                 \"media_type\":\"image/png\",\"size\":3}}]"
                    .to_string(),
            ),
            (
                "user_blocks".to_string(),
                r#"[{"type":"text","text":"plain words"}]"#.to_string(),
            ),
            (
                "user_blocks".to_string(),
                "[{\"type\":\"turn_context\",\"text\":\"<context>\\nonly context\\n</context>\"}]"
                    .to_string(),
            ),
        ];
        assert_eq!(after, expected);

        connection
            .execute_batch("PRAGMA user_version = 0;")
            .expect("the round trip that drops the version");
        let replayed = plan(&connection).expect("classified by shape");
        apply(&mut connection, replayed, &Context::adopting(Some("p"))).expect("replay");
        assert_eq!(
            stored_messages(&connection),
            expected,
            "a replay finds nothing left in the old shape"
        );
    }

    /// One image in two rows becomes one blob with two references, each row in the reference shape;
    /// a row with no image and a converted row are left alone, so the replay is a no-op.
    #[test]
    fn inline_images_move_into_blobs_once() {
        let mut connection = store_as_0_42_left_it();
        plant_session(&connection, "s");
        // "hello", base64.
        let inline = "{\"type\":\"base64\",\"media_type\":\"image/png\",\"data\":\"aGVsbG8=\"}";
        plant_message(
            &connection,
            "s",
            "user_blocks",
            &format!(
                "[{{\"type\":\"text\",\"text\":\"look\"}},{{\"type\":\"image\",\"source\":{inline}}}]"
            ),
        );
        plant_message(
            &connection,
            "s",
            "tool_results",
            &format!(
                "[{{\"type\":\"tool_result\",\"tool_use_id\":\"u1\",\"content\":[{{\"type\":\"image\",\
                 \"source\":{inline}}}],\"is_error\":false}}]"
            ),
        );
        plant_message(&connection, "s", "user", "no image here");
        // A tool call whose arguments happen to be shaped like an image source: the model's words,
        // not an image Meka stored, so they must be left exactly as they were.
        let arguments = format!(
            "[{{\"type\":\"tool_use\",\"id\":\"t1\",\"name\":\"scratchpad_write\",\"input\":{inline}}}]"
        );
        plant_message(&connection, "s", "assistant", &arguments);
        let first = plan(&connection).expect("classified");
        apply(&mut connection, first, &Context::adopting(Some("p"))).expect("migrated");

        let hash = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";
        let (count, size, media_type): (i64, i64, String) = connection
            .query_row(
                "SELECT count(*), max(size_bytes), max(media_type) FROM blobs",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("blobs");
        assert_eq!((count, size, media_type.as_str()), (1, 5, "image/png"));
        let references: i64 = connection
            .query_row(
                "SELECT count(*) FROM message_blobs WHERE hash = ?1",
                [hash],
                |row| row.get(0),
            )
            .expect("references");
        assert_eq!(references, 2);
        let after = stored_messages(&connection);
        assert!(
            after.iter().take(2).all(|(_, content)| {
                content.contains(&format!("\"hash\":\"{hash}\"")) && !content.contains("aGVsbG8=")
            }),
            "both rows reference the blob and neither carries the bytes: {after:?}"
        );
        assert_eq!(
            after[2],
            (
                "user_blocks".to_string(),
                r#"[{"type":"text","text":"no image here"}]"#.to_string()
            )
        );
        assert_eq!(
            after[3],
            ("assistant".to_string(), arguments),
            "a tool call's arguments are not an image, whatever their shape"
        );

        connection
            .execute_batch("PRAGMA user_version = 0;")
            .expect("the round trip that drops the version");
        let replayed = plan(&connection).expect("classified by shape");
        apply(&mut connection, replayed, &Context::adopting(Some("p"))).expect("replay");
        assert_eq!(stored_messages(&connection), after);
    }

    /// The 0.46 names land on a store shaped as 0.45 left it: three columns and four indexes are
    /// renamed, the JSON in two of the columns moves with them, and a replay over the renamed
    /// store, which puts `gate_spec` and `claimed_until` back through the frozen 0.43 step, drops
    /// them again and rewrites nothing.
    #[test]
    fn the_0_46_names_land_and_replay_as_a_no_op() {
        fn indexes(connection: &rusqlite::Connection) -> Vec<String> {
            connection
                .prepare("SELECT name FROM sqlite_master WHERE type = 'index' ORDER BY name")
                .expect("prepare")
                .query_map([], |row| row.get(0))
                .expect("query")
                .collect::<rusqlite::Result<_>>()
                .expect("rows")
        }
        fn job_spec(connection: &rusqlite::Connection, id: &str) -> (String, Option<String>) {
            connection
                .query_row(
                    "SELECT gate_spec_json, claim_expires_at FROM schedules WHERE id = ?1",
                    [id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .expect("the row survives")
        }
        let mut connection = store_as_0_42_left_it();
        let before = stopped_before(&mut connection, "columns_follow_one_naming_rule");
        plant_session(&connection, "s");
        let watched = r#"{"tool":{"name":"t","arguments":{}},"when":{"at":{"pointer":"/chats","is":"not-empty"}}}"#;
        // A command that merely contains the word is the operator's text, not a pointer test.
        let plain = r#"{"shell":{"command":"echo not-empty"},"when":"changed"}"#;
        for (id, kind, spec) in [("watched", "tool", watched), ("plain", "shell", plain)] {
            connection
                .execute(
                    "INSERT INTO scheduled_jobs (id, session_id, kind, spec, prompt, gate_kind, \
                     gate_spec, gate_permission, claimed_by, claimed_until, created_at, \
                     next_fire_at) \
                     VALUES (?1, 's', 'every', '1h', 'p', ?2, ?3, 'read', 'host', 'later', 'now', \
                     'soon')",
                    rusqlite::params![id, kind, spec],
                )
                .expect("a gated job");
        }
        connection
            .execute(
                "INSERT INTO memories (name, description, recorded_at, updated_at) \
                 VALUES ('m', 'd', 'then', 'now')",
                [],
            )
            .expect("a memory");
        let signed = r#"[{"type":"thinking","thinking":"hmm","opaque":{"kind":"signed","signature":"SIG"}},{"type":"text","text":"hi"}]"#;
        let sealed = r#"[{"type":"thinking","thinking":"s","opaque":{"kind":"sealed","encrypted_content":"E","id":"rs_1"}}]"#;
        // The same shape inside a tool call's arguments is the model's, and stays as it was.
        let arguments = r#"[{"type":"tool_use","id":"t1","name":"memory_write","input":{"opaque":{"kind":"signed"}}}]"#;
        plant_message(&connection, "s", "assistant", signed);
        plant_message(&connection, "s", "assistant", sealed);
        plant_message(&connection, "s", "assistant", arguments);
        plant_message(&connection, "s", "user", "a plain row that says opaque");

        let first = plan(&connection).expect("planned");
        assert_eq!(
            first.from, before,
            "this entry and the ones after it are pending"
        );
        apply(&mut connection, first, &Context::default()).expect("migrated");

        let scheduled = table_columns(&connection, "schedules").expect("columns");
        let memories = table_columns(&connection, "memories").expect("columns");
        for (table, gone, renamed) in [
            (&scheduled, "gate_spec", "gate_spec_json"),
            (&scheduled, "claimed_until", "claim_expires_at"),
            (&memories, "recorded_at", "created_at"),
        ] {
            assert!(!table.iter().any(|c| c == gone), "{gone} should be renamed");
            assert!(table.iter().any(|c| c == renamed), "{renamed} should exist");
        }
        assert_eq!(
            job_spec(&connection, "watched"),
            (
                r#"{"tool":{"name":"t","arguments":{}},"when":{"at":{"pointer":"/chats","is":"not_empty"}}}"#.to_string(),
                Some("later".to_string())
            ),
            "the pointer test is respelled and the lease carries over under its new name"
        );
        assert_eq!(job_spec(&connection, "plain").0, plain);
        let created: String = connection
            .query_row(
                "SELECT created_at FROM memories WHERE name = 'm'",
                [],
                |row| row.get(0),
            )
            .expect("the memory survives");
        assert_eq!(created, "then");
        let after = stored_messages(&connection);
        assert_eq!(
            after,
            vec![
                (
                    "assistant".to_string(),
                    r#"[{"type":"thinking","opaque":{"type":"signed","signature":"SIG"},"parts":[{"kind":"reasoning","text":"hmm"}]},{"type":"text","text":"hi"}]"#.to_string()
                ),
                // Respelled; the 0.87 step names no endpoint on a sealed block from before it.
                (
                    "assistant".to_string(),
                    r#"[{"type":"thinking","opaque":{"type":"sealed","encrypted_content":"E","id":"rs_1","origin":null},"parts":[{"kind":"summary","text":"s"}]}]"#.to_string()
                ),
                ("assistant".to_string(), arguments.to_string()),
                (
                    "user_blocks".to_string(),
                    r#"[{"type":"text","text":"a plain row that says opaque"}]"#.to_string()
                ),
            ]
        );
        let names = indexes(&connection);
        for renamed in [
            "idx_sessions_parent_session_id",
            "idx_schedules_next_fire_at",
            "idx_schedules_session_id",
            "idx_memories_priority_created_at",
        ] {
            assert!(names.iter().any(|n| n == renamed), "{renamed} should exist");
        }
        for gone in [
            "idx_sessions_parent",
            "idx_scheduled_jobs_next_fire",
            "idx_scheduled_jobs_session",
            "memories_rank",
            "idx_memories_rank",
        ] {
            assert!(!names.iter().any(|n| n == gone), "{gone} should be renamed");
        }
        let shape = fingerprint(&connection);

        connection
            .execute_batch("PRAGMA user_version = 0;")
            .expect("the round trip that drops the version");
        let replayed = plan(&connection).expect("classified by shape");
        apply(&mut connection, replayed, &Context::default()).expect("replay");
        assert_eq!(
            fingerprint(&connection),
            shape,
            "the columns the frozen step re-added are dropped again"
        );
        assert_eq!(stored_messages(&connection), after);
        assert_eq!(
            job_spec(&connection, "watched").1,
            Some("later".to_string())
        );
    }

    /// A caller that read the file and knows no default leaves a bare row bare rather than
    /// inventing a level; one that could not read the file is refused, below.
    #[test]
    fn a_bare_row_stays_bare_when_no_default_is_known() {
        let mut connection = store_as_0_42_left_it();
        plant_session(&connection, "bare");
        let first = plan(&connection).expect("classified");
        apply(&mut connection, first, &Context::adopting(Some("p"))).expect("migrated");
        assert_eq!(level_of(&connection, "bare"), (None, 0));
    }

    /// The store 0.46.0 left when launched against an unreadable config: the frozen approvals step
    /// ran, stamped nothing, and the ledger moved past it. A root row and a sub-agent's row that
    /// recorded no level, brought to the entry before the head one.
    fn store_the_approvals_step_passed_over() -> (rusqlite::Connection, u32) {
        let mut connection = store_as_0_42_left_it();
        plant_session(&connection, "bare");
        plant_session(&connection, "sub-agent");
        connection
            .execute_batch("UPDATE sessions SET parent_session_id = 'bare' WHERE id = 'sub-agent'")
            .expect("shape the rows");
        let from = stopped_before(
            &mut connection,
            "root_rows_take_the_default_level_once_the_config_reads",
        );
        assert_eq!(
            level_of(&connection, "bare"),
            (None, 0),
            "the frozen step must have left the root row bare for this to test anything"
        );
        (connection, from)
    }

    /// The gap the head step closes: a root row the approvals step passed over takes the file's
    /// default once a run can read it, a sub-agent's row does not, and a replay over the stamped
    /// store rewrites nothing.
    #[test]
    fn a_root_row_the_approvals_step_passed_over_takes_the_default_once_the_config_reads() {
        let (mut connection, _) = store_the_approvals_step_passed_over();
        let first = plan(&connection).expect("classified");
        apply(
            &mut connection,
            first,
            &Context::adopting(Some("p")).starting_at("read"),
        )
        .expect("migrated");
        assert_eq!(level_of(&connection, "bare"), (Some("read".to_string()), 0));
        assert_eq!(
            level_of(&connection, "sub-agent"),
            (None, 0),
            "a sub-agent's level travels in its spawn terms, not on the row"
        );

        connection
            .execute_batch("PRAGMA user_version = 0;")
            .expect("the round trip that drops the version");
        let replayed = plan(&connection).expect("classified by shape");
        apply(
            &mut connection,
            replayed,
            &Context::adopting(Some("p")).starting_at("workspace"),
        )
        .expect("the replay must not fail");
        assert_eq!(
            level_of(&connection, "bare"),
            (Some("read".to_string()), 0),
            "a replay only fills what is empty"
        );
        assert_eq!(level_of(&connection, "sub-agent"), (None, 0));
    }

    /// The 0.44 refusal, for a level: with a root row to stamp and no file to take the level from,
    /// the migration errors rather than advancing past the stamp, and the transaction it aborts
    /// takes `user_version` back with it. The sub-agent's row is not among the rows counted.
    #[test]
    fn a_bare_root_row_refuses_the_migration_while_the_config_cannot_be_read() {
        let (mut connection, from) = store_the_approvals_step_passed_over();
        let pending = plan(&connection).expect("classified");
        assert!(pending.has_work());
        let error = apply(&mut connection, pending, &Context::on_unreadable_config())
            .expect_err("a root row without a level refuses an unreadable config");
        assert!(
            error
                .to_string()
                .contains("cannot record a level for 1 root session(s)"),
            "{error}"
        );
        assert_eq!(
            user_version(&connection).expect("read the version back"),
            from,
            "the transaction rolled back, so the version must not have moved"
        );
        assert_eq!(level_of(&connection, "bare"), (None, 0));
    }

    /// With nothing to stamp there is nothing to refuse: a store whose root rows all record a
    /// level opens under an unreadable config, which is what keeps `meka profile remove` and its
    /// siblings able to repair the file. A sub-agent's row without a level is not a reason.
    #[test]
    fn a_store_with_no_bare_root_row_opens_while_the_config_cannot_be_read() {
        let mut connection = store_as_0_42_left_it();
        plant_session(&connection, "pinned");
        plant_session(&connection, "sub-agent");
        connection
            .execute_batch(
                "UPDATE sessions SET permission = 'read' WHERE id = 'pinned';
                 UPDATE sessions SET parent_session_id = 'pinned' WHERE id = 'sub-agent';",
            )
            .expect("shape the rows");
        stopped_before(
            &mut connection,
            "root_rows_take_the_default_level_once_the_config_reads",
        );
        let pending = plan(&connection).expect("classified");
        apply(&mut connection, pending, &Context::on_unreadable_config())
            .expect("nothing to stamp, so nothing to refuse");
        assert_eq!(
            user_version(&connection).expect("read the version back"),
            MIGRATIONS.len() as u32
        );
        assert_eq!(
            level_of(&connection, "pinned"),
            (Some("read".to_string()), 0)
        );
        assert_eq!(level_of(&connection, "sub-agent"), (None, 0));
    }

    /// The OAuth rows a 0.42 store holds arrive in the new table under kind `oauth`, and the table
    /// they came from is gone. Nothing outside this module may know it ever existed, which is only
    /// true if the copy is complete.
    #[test]
    fn every_oauth_credential_carries_over_and_the_old_table_goes() {
        let mut connection = store_as_0_42_left_it();
        connection
            .execute_batch(
                "INSERT INTO mcp_oauth_credentials (server_name, credentials_json, updated_at) \
                 VALUES ('docs', '{\"access_token\":\"at1\"}', '2026-01-01T00:00:00Z'), \
                        ('api',  '{\"access_token\":\"at2\"}', '2026-01-02T00:00:00Z')",
            )
            .expect("two authorized servers");

        let plan = plan(&connection).expect("classified");
        apply(&mut connection, plan, &Context::adopting(Some("p"))).expect("migrated");

        let mut statement = connection
            .prepare("SELECT server, kind, secret, updated_at FROM mcp_credentials ORDER BY 1")
            .expect("the new table exists");
        let rows: Vec<(String, String, String, String)> = statement
            .query_map([], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })
            .expect("query")
            .collect::<rusqlite::Result<_>>()
            .expect("rows");
        assert_eq!(
            rows,
            vec![
                (
                    "api".to_string(),
                    "oauth".to_string(),
                    "{\"access_token\":\"at2\"}".to_string(),
                    "2026-01-02T00:00:00Z".to_string(),
                ),
                (
                    "docs".to_string(),
                    "oauth".to_string(),
                    "{\"access_token\":\"at1\"}".to_string(),
                    "2026-01-01T00:00:00Z".to_string(),
                ),
            ],
            "every row carries over, at kind oauth, with its timestamp"
        );

        let old: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master \
                 WHERE type = 'table' AND name = 'mcp_oauth_credentials'",
                [],
                |row| row.get(0),
            )
            .expect("query");
        assert_eq!(old, 0, "the table named for one kind is gone");
    }

    /// Every MCP credential is bound once to the URL its server is configured with, a row no
    /// server claims to none; a replay rebinds nothing, not even a row bound to none whose name a
    /// server has taken since; and while a row is to be bound, an unreadable config, or a `url`
    /// the environment leaves unresolved, refuses the migration whole rather than binding it to
    /// nothing or to the literal.
    #[test]
    fn every_mcp_credential_is_bound_once_to_its_server_s_url() {
        let mut connection = store_as_0_42_left_it();
        let from = stopped_before(&mut connection, "mcp_credentials_name_their_endpoint");
        connection
            .execute_batch(
                "INSERT INTO mcp_credentials (server, kind, secret, updated_at) VALUES \
                 ('docs', 'oauth', '{}', '2026-01-01T00:00:00Z'), \
                 ('docs', 'client_secret', 'cs', '2026-01-01T00:00:00Z'), \
                 ('gone', 'bearer', 'b', '2026-01-01T00:00:00Z')",
            )
            .expect("three stored credentials");
        let endpoints = |connection: &rusqlite::Connection| -> Vec<(String, String, String)> {
            let mut statement = connection
                .prepare("SELECT server, kind, endpoint FROM mcp_credentials ORDER BY 1, 2")
                .expect("the column exists");
            statement
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
                .expect("query")
                .collect::<rusqlite::Result<_>>()
                .expect("rows")
        };

        let pending = plan(&connection).expect("classified");
        let error = apply(&mut connection, pending, &Context::on_unreadable_config())
            .expect_err("a row to bind refuses an unreadable config");
        assert!(
            error
                .to_string()
                .contains("cannot bind 3 MCP credential(s)"),
            "{error}"
        );
        assert_eq!(user_version(&connection).expect("version"), from);

        let pending = plan(&connection).expect("classified");
        let error = apply(
            &mut connection,
            pending,
            &Context::adopting(Some("p")).binding_mcp_credentials_to(vec![(
                "docs".to_string(),
                Err("environment variable(s) [\"HOST\"] are unset".to_string()),
            )]),
        )
        .expect_err("a row to bind refuses a url the environment leaves unresolved");
        assert!(
            error.to_string().contains(
                "cannot bind 2 MCP credential(s) to 'docs' while its `url` does not resolve: \
                 environment variable(s) [\"HOST\"] are unset"
            ),
            "{error}"
        );
        assert_eq!(user_version(&connection).expect("version"), from);

        let pending = plan(&connection).expect("classified");
        apply(
            &mut connection,
            pending,
            &Context::adopting(Some("p")).binding_mcp_credentials_to(vec![(
                "docs".to_string(),
                Ok("https://docs.example/mcp".to_string()),
            )]),
        )
        .expect("migrated");
        let bound = vec![
            (
                "docs".to_string(),
                "client_secret".to_string(),
                "https://docs.example/mcp".to_string(),
            ),
            (
                "docs".to_string(),
                "oauth".to_string(),
                "https://docs.example/mcp".to_string(),
            ),
            ("gone".to_string(), "bearer".to_string(), String::new()),
        ];
        assert_eq!(endpoints(&connection), bound);

        connection
            .execute_batch("PRAGMA user_version = 0;")
            .expect("the round trip that drops the version");
        let replayed = plan(&connection).expect("classified by shape");
        apply(
            &mut connection,
            replayed,
            &Context::adopting(Some("p")).binding_mcp_credentials_to(vec![
                (
                    "docs".to_string(),
                    Ok("https://elsewhere.example/mcp".to_string()),
                ),
                (
                    "gone".to_string(),
                    Ok("https://new.example/mcp".to_string()),
                ),
            ]),
        )
        .expect("the replay must not fail");
        assert_eq!(endpoints(&connection), bound, "a replay rebinds nothing");
    }

    /// Rule 3, for the step that rebuilds a table rather than altering one. A bare `CREATE TABLE`
    /// here would fail with `table … already exists` and refuse the store on every start.
    #[test]
    fn a_replay_neither_fails_nor_discards_a_stored_credential() {
        let mut connection = store_as_0_42_left_it();
        connection
            .execute_batch(
                "INSERT INTO mcp_oauth_credentials (server_name, credentials_json, updated_at) \
                 VALUES ('docs', '{\"access_token\":\"at1\"}', '2026-01-01T00:00:00Z')",
            )
            .expect("one authorized server");
        let first = plan(&connection).expect("classified");
        apply(&mut connection, first, &Context::adopting(Some("first"))).expect("migrated");

        // A secret acquired after the migration, of a kind the old table could not hold.
        connection
            .execute_batch(
                "INSERT INTO mcp_credentials (server, kind, secret, updated_at) \
                 VALUES ('docs', 'client_secret', 'cs-not-a-real-secret', '2026-02-01T00:00:00Z')",
            )
            .expect("a client secret beside the bundle");
        connection
            .execute_batch("PRAGMA user_version = 0;")
            .expect("the round trip that drops the version");

        let replayed = plan(&connection).expect("classified by shape");
        apply(
            &mut connection,
            replayed,
            &Context::adopting(Some("second")),
        )
        .expect("the replay must not fail");

        let kinds: Vec<String> = connection
            .prepare("SELECT kind FROM mcp_credentials WHERE server = 'docs' ORDER BY 1")
            .expect("prepare")
            .query_map([], |row| row.get(0))
            .expect("query")
            .collect::<rusqlite::Result<_>>()
            .expect("rows");
        assert_eq!(
            kinds,
            vec!["client_secret".to_string(), "oauth".to_string()],
            "a replay leaves both secrets where they were"
        );
    }

    /// The store the broken build actually left, rebuilt by hand rather than by this ledger.
    ///
    /// Every other test here derives its "before" from the code under test, which is why none of
    /// them could see the renumbering and why none of them reaches
    /// [`mcp_credentials_exist_on_every_store`]'s body: by the time index 7 runs, index 4 has
    /// always just created the table. This one writes the damaged shape out in SQL -- stamped past
    /// the step, `mcp_credentials` absent, `mcp_oauth_credentials` still holding a bundle -- so the
    /// repair has something to repair. Without it the `CREATE TABLE`, the `INSERT … SELECT` and the
    /// `DROP TABLE` are all dead under test, and a wrong column name or a mistyped `kind` would
    /// lose every user's OAuth bundle with the suite green.
    #[test]
    fn the_repair_rebuilds_a_table_the_renumbered_ledger_skipped() {
        let mut connection = store_as_0_42_left_it();
        connection
            .execute_batch(
                // What that build had done by the time it stamped 5: named the provider, and
                // skipped the table. Written out rather than run, because a store built from
                // today's list cannot be missing a step today's list contains.
                "ALTER TABLE sessions ADD COLUMN provider TEXT NOT NULL DEFAULT '';
                 INSERT INTO mcp_oauth_credentials (server_name, credentials_json, updated_at) \
                 VALUES ('docs', '{\"access_token\":\"at1\"}', '2026-01-01T00:00:00Z');
                 PRAGMA user_version = 5;",
            )
            .expect("the shape the renumbered ledger left");

        let planned = plan(&connection).expect("classified");
        assert_eq!(planned.from, 5, "taken at its word, as a version is");
        apply(&mut connection, planned, &Context::adopting(Some("p"))).expect("repaired");

        let carried: Vec<(String, String, String)> = connection
            .prepare("SELECT server, kind, secret FROM mcp_credentials")
            .expect("the table the broken build never created")
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .expect("query")
            .collect::<rusqlite::Result<_>>()
            .expect("rows");
        assert_eq!(
            carried,
            vec![(
                "docs".to_string(),
                "oauth".to_string(),
                "{\"access_token\":\"at1\"}".to_string()
            )],
            "the bundle is carried across under the kind the reader looks for, not dropped"
        );
        let old: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = \
                 'mcp_oauth_credentials'",
                [],
                |row| row.get(0),
            )
            .expect("count the superseded table");
        assert_eq!(
            old, 0,
            "and the table it came from is gone, as on any other path"
        );
        assert_eq!(
            user_version(&connection).expect("read the version back"),
            MIGRATIONS.len() as u32,
            "a repaired store is at head like any other"
        );
    }

    /// Rule 3 for [`sessions_forget_their_model_overrides`], on the store that makes it bite.
    ///
    /// A fresh install on the broken build never ran the step that *added* the override columns,
    /// yet is stamped past the step that drops them. Replaying the drop over that store is the only
    /// way its guard is ever consulted: on every path built from the current ledger, index 3 has
    /// added the columns before index 6 removes them. Drop the guard and this is the one test that
    /// notices, while such a store would be refused on every start with `no such column`.
    #[test]
    fn dropping_the_override_columns_replays_over_a_store_that_never_had_them() {
        let mut connection = store_as_0_42_left_it();
        connection
            .execute_batch(
                "ALTER TABLE sessions ADD COLUMN provider TEXT NOT NULL DEFAULT '';
                 CREATE TABLE mcp_credentials (
                     server_name TEXT NOT NULL,
                     kind        TEXT NOT NULL,
                     secret      TEXT NOT NULL,
                     updated_at  TEXT NOT NULL,
                     PRIMARY KEY (server_name, kind)
                 );
                 DROP TABLE mcp_oauth_credentials;
                 PRAGMA user_version = 5;",
            )
            .expect("a fresh store as the broken build built one");

        let planned = plan(&connection).expect("classified");
        apply(&mut connection, planned, &Context::adopting(Some("p")))
            .expect("the drop must skip a column that was never added, not fail on it");

        let columns: Vec<String> = connection
            .prepare("SELECT name FROM pragma_table_info('sessions')")
            .expect("prepare")
            .query_map([], |row| row.get(0))
            .expect("query")
            .collect::<rusqlite::Result<_>>()
            .expect("rows");
        assert!(
            !columns.iter().any(|column| column == "model_override")
                && !columns.iter().any(|column| column == "base_url_override"),
            "and leaves the table without them either way: {columns:?}"
        );
    }

    /// Every job survives losing the column, keeps its schedule, and is still readable afterwards.
    ///
    /// The column sat at index 9 of a positionally-decoded row, so dropping it moves four fields
    /// under the reader. Reading the schedule and the fire time back out is what would catch a
    /// half-applied shift: a timestamp read from the wrong column does not parse.
    #[test]
    fn a_job_survives_losing_the_isolated_column() {
        let mut connection = store_as_0_42_left_it();
        connection
            .execute_batch(
                "INSERT INTO sessions (id, created_at, updated_at) \
                 VALUES ('s1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
                 INSERT INTO scheduled_jobs \
                   (id, session_id, kind, spec, prompt, isolated, created_at, next_fire_at) \
                 VALUES ('j-solo', 's1', 'every', '1h', 'check the feed', 1, \
                         '2026-01-01T00:00:00Z', '2026-01-01T01:00:00Z'), \
                        ('j-joined', 's1', 'every', '2h', 'check the other feed', 0, \
                         '2026-01-01T00:00:00Z', '2026-01-01T02:00:00Z')",
            )
            .expect("one job of each kind");

        let planned = plan(&connection).expect("classified");
        apply(&mut connection, planned, &Context::adopting(Some("p"))).expect("migrated");

        let columns: Vec<String> = connection
            .prepare("SELECT name FROM pragma_table_info('schedules')")
            .expect("prepare")
            .query_map([], |row| row.get(0))
            .expect("query")
            .collect::<rusqlite::Result<_>>()
            .expect("rows");
        assert!(
            !columns.iter().any(|column| column == "isolated"),
            "the column is gone: {columns:?}"
        );

        let rows: Vec<(String, String, String)> = connection
            .prepare("SELECT id, spec, next_fire_at FROM schedules ORDER BY id")
            .expect("prepare")
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .expect("query")
            .collect::<rusqlite::Result<_>>()
            .expect("rows");
        assert_eq!(
            rows,
            vec![
                (
                    "j-joined".to_string(),
                    "2h".to_string(),
                    "2026-01-01T02:00:00Z".to_string()
                ),
                (
                    "j-solo".to_string(),
                    "1h".to_string(),
                    "2026-01-01T01:00:00Z".to_string()
                ),
            ],
            "both jobs keep their schedule and their next fire; the one that was isolated is now \
             an ordinary job on the same session"
        );
    }

    /// Rule 3 for the column drop. A bare `ALTER TABLE … DROP COLUMN` would fail with
    /// `no such column: isolated` on the second pass and refuse the store on every start.
    #[test]
    fn dropping_the_isolated_column_replays_cleanly() {
        let mut connection = store_as_0_42_left_it();
        connection
            .execute_batch(
                "INSERT INTO sessions (id, created_at, updated_at) \
                 VALUES ('s1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
                 INSERT INTO scheduled_jobs \
                   (id, session_id, kind, spec, prompt, isolated, created_at, next_fire_at) \
                 VALUES ('j1', 's1', 'every', '1h', 'watch it', 1, \
                         '2026-01-01T00:00:00Z', '2026-01-01T01:00:00Z')",
            )
            .expect("a job");
        let first = plan(&connection).expect("classified");
        apply(&mut connection, first, &Context::adopting(Some("p"))).expect("migrated");

        connection
            .execute_batch("PRAGMA user_version = 0;")
            .expect("the round trip that drops the version");
        let replayed = plan(&connection).expect("classified by shape");
        apply(&mut connection, replayed, &Context::adopting(Some("p")))
            .expect("the replay must not fail");

        let surviving: i64 = connection
            .query_row("SELECT COUNT(*) FROM schedules", [], |row| row.get(0))
            .expect("query");
        assert_eq!(surviving, 1, "and the job is still there");
    }

    /// The step speaks exactly when it has something to say, and says which profile it chose.
    ///
    /// Both halves matter and both were wrong. It warned on the literal first run of a fresh
    /// install, where there are no sessions to leave without a provider, which teaches a reader to
    /// skip the message that does matter. And it adopted a profile for every carried-forward
    /// session in silence: for anyone with two accounts that is a guess, and a session that ran on
    /// the other one now names this one and bills here when resumed.
    #[test]
    fn the_step_reports_the_profile_it_adopted_and_only_then() {
        // INFO rather than WARN, because the adoption notice is a lifecycle signpost and the
        // empty-profile complaint above it is a warning; capturing both keeps one test honest
        // about which level each uses.
        let migrate = |plant: bool, default: Option<&str>| -> String {
            let captured = crate::streams::capture::capture_logs(tracing::Level::INFO);
            let mut connection = store_as_0_42_left_it();
            if plant {
                plant_session(&connection, "carried");
            }
            let plan = plan(&connection).expect("classified");
            apply(&mut connection, plan, &Context::adopting(default)).expect("migrated");
            captured.logged()
        };

        let text = migrate(true, Some("work"));
        assert!(
            text.contains("recorded provider profile 'work'") && text.contains(" 1 session"),
            "the adoption must name the profile and how many rows it touched: {text}"
        );

        // Nothing carried forward: the step still runs and still has nothing to report.
        let text = migrate(false, Some("work"));
        assert!(
            !text.contains("recorded provider profile"),
            "a store with no sessions has nothing to adopt: {text}"
        );
        let text = migrate(false, None);
        assert!(
            !text.contains("left without one"),
            "a fresh install must not be warned about sessions it does not have: {text}"
        );
    }

    #[test]
    fn each_fire_mode_becomes_its_predicate() {
        for (fire, expected) in [("on-change", "changed"), ("on-success", "succeeded")] {
            let mut connection = store_as_0_42_left_it();
            plant_job(&connection, "job", Some("gh pr checks"), Some(fire));
            let plan = plan(&connection).expect("classified");
            apply(&mut connection, plan, &Context::default()).expect("converted");

            let (kind, spec) = gate_of(&connection, "job");
            assert_eq!(kind.as_deref(), Some("shell"));
            let spec: serde_json::Value =
                serde_json::from_str(&spec.expect("a spec")).expect("valid JSON");
            assert_eq!(spec["shell"]["command"], "gh pr checks");
            assert_eq!(spec["when"], expected);
        }
    }

    /// A command is arbitrary user text and has to survive byte for byte. The corpus is the one the
    /// retired Python script used, for the same reason it chose it.
    #[test]
    fn a_command_with_quotes_newlines_and_non_ascii_survives() {
        let awkward = "curl -f 'https://x' # naïve — ünïcødé ✓ 日本語\nsecond \"line\"\\";
        let mut connection = store_as_0_42_left_it();
        plant_job(&connection, "job", Some(awkward), Some("on-change"));
        let plan = plan(&connection).expect("classified");
        apply(&mut connection, plan, &Context::default()).expect("converted");

        let (_, spec) = gate_of(&connection, "job");
        let spec: serde_json::Value =
            serde_json::from_str(&spec.expect("a spec")).expect("valid JSON");
        assert_eq!(spec["shell"]["command"], awkward);
    }

    /// The expensive failure, and the reason the unconvertible row is written the way it is.
    ///
    /// 0.42 refused to load these, so they never fired. Leaving both gate columns null would read
    /// as *no gate at all*, turning a watcher that never fired into a timer that fires every
    /// interval. Setting `gate_kind` without `gate_spec` keeps them refused by the reader's own
    /// corrupt-row rule, which names no version and would say the same of a hand-edited row.
    #[test]
    fn a_gate_that_cannot_be_converted_stays_refused_rather_than_becoming_ungated() {
        let mut connection = store_as_0_42_left_it();
        plant_job(
            &connection,
            "unknown-fire",
            Some("echo hi"),
            Some("on-tuesday"),
        );
        plant_job(&connection, "half-written", Some("echo hi"), None);
        plant_job(&connection, "no-command", None, Some("on-change"));
        let plan = plan(&connection).expect("classified");
        apply(&mut connection, plan, &Context::default()).expect("converted");

        for id in ["unknown-fire", "half-written", "no-command"] {
            let (kind, spec) = gate_of(&connection, id);
            assert_eq!(kind.as_deref(), Some("shell"), "{id} keeps a gate kind");
            assert_eq!(
                spec, None,
                "{id} must stay unreadable, because a null kind *and* spec reads as ungated"
            );
        }
    }

    #[test]
    fn the_retired_columns_are_gone_and_the_lease_columns_are_present() {
        let mut connection = store_as_0_42_left_it();
        let plan = plan(&connection).expect("classified");
        apply(&mut connection, plan, &Context::default()).expect("converted");

        let columns = table_columns(&connection, "schedules").expect("columns");
        for gone in ["gate_command", "gate_fire"] {
            assert!(
                !columns.iter().any(|c| c == gone),
                "{gone} should be dropped"
            );
        }
        for present in [
            "gate_kind",
            "gate_spec_json",
            "claimed_by",
            "claim_expires_at",
            "attempts",
        ] {
            assert!(
                columns.iter().any(|c| c == present),
                "{present} should exist"
            );
        }
    }

    /// Enforcement is suspended for the steps, so `apply` has to put it back. A connection left
    /// with foreign keys off would go on serving the whole process, silently accepting writes the
    /// schema forbids.
    #[test]
    fn foreign_keys_are_suspended_for_the_steps_and_restored_afterwards() {
        let mut connection = store_as_0_42_left_it();
        connection
            .execute_batch("PRAGMA foreign_keys = ON;")
            .expect("enforcement on, as `Store::open` leaves it");
        let plan = plan(&connection).expect("classified");
        apply(&mut connection, plan, &Context::default()).expect("migrated");

        let enforcing: i64 = connection
            .query_row("PRAGMA foreign_keys", [], |row| row.get(0))
            .expect("readable");
        assert_eq!(
            enforcing, 1,
            "foreign keys must be back on after a migration"
        );
    }

    /// The count is what decides whether a migration is refused, so a constant in its place disarms
    /// the guard while every other test still passes. The comparison that reads this is `after >
    /// before`, which any constant return value makes false, so the value itself has to be pinned.
    #[test]
    fn dangling_references_are_counted_rather_than_assumed() {
        let mut connection = store_as_0_42_left_it();
        let transaction = connection.transaction().expect("a transaction");
        assert_eq!(
            count_dangling_references(&transaction).expect("count"),
            0,
            "a store with no rows has nothing dangling"
        );
        drop(transaction);

        // Only reachable with enforcement off, which is how these rows come to exist at all.
        connection
            .execute_batch(
                "PRAGMA foreign_keys = OFF;
                 INSERT INTO scheduled_jobs (id, session_id, kind, spec, prompt, created_at, \
                     next_fire_at) \
                 VALUES ('a', 'no-such-session', 'every', '6h', 'p', 'now', 'later');
                 INSERT INTO scheduled_jobs (id, session_id, kind, spec, prompt, created_at, \
                     next_fire_at) \
                 VALUES ('b', 'no-such-session', 'every', '6h', 'p', 'now', 'later');",
            )
            .expect("two orphaned rows");
        let transaction = connection.transaction().expect("a transaction");
        assert_eq!(
            count_dangling_references(&transaction).expect("count"),
            2,
            "both orphans are counted, not just noticed"
        );
    }

    /// The warning is the only signal a user gets that a job was left inert, and the only place the
    /// ids appear. Nothing else reads the log, so without this the guard can be inverted to fire on
    /// the empty case and stay green.
    #[test]
    fn only_a_store_with_unreadable_gates_is_warned_about() {
        let logs = crate::streams::capture::capture_logs(tracing::Level::WARN);

        let mut clean = store_as_0_42_left_it();
        plant_job(&clean, "fine", Some("gh pr checks"), Some("on-change"));
        let clean_plan = plan(&clean).expect("classified");
        apply(&mut clean, clean_plan, &Context::default()).expect("converted");
        assert!(
            !logs.logged().contains("stay inert"),
            "a store whose gates all convert must not be warned about: {}",
            logs.logged()
        );

        let mut damaged = store_as_0_42_left_it();
        plant_job(&damaged, "unreadable", Some("echo hi"), Some("on-tuesday"));
        let damaged_plan = plan(&damaged).expect("classified");
        apply(&mut damaged, damaged_plan, &Context::default()).expect("converted");
        let warnings = logs.logged();
        assert!(warnings.contains("stay inert"), "{warnings}");
        assert!(
            warnings.contains("unreadable"),
            "the warning must name the row, since nothing else will: {warnings}"
        );
    }

    /// The whole point of suspending enforcement, and until [`with_foreign_keys_suspended`] was
    /// split out there was no way to reach it: no shipped migration rebuilds a table, so nothing
    /// could exercise the case the suspension exists for.
    ///
    /// `sessions` is the parent of `messages`, `tool_outputs`, `scheduled_jobs` and
    /// `background_tasks`, every one `ON DELETE CASCADE`. SQLite's documented procedure for the
    /// table changes `ALTER TABLE` cannot express ends in `DROP TABLE sessions`, and with
    /// enforcement on that deletes the entire conversation history inside a transaction that then
    /// commits successfully. Measured before the fix: one child row before, zero after.
    #[test]
    fn a_step_that_rebuilds_a_parent_table_does_not_delete_its_children() {
        let mut connection = store_as_0_42_left_it();
        connection
            .execute_batch(
                "PRAGMA foreign_keys = ON;
                 INSERT INTO sessions (id, created_at, updated_at) VALUES ('s', 'x', 'x');
                 INSERT INTO messages (session_id, role, content, created_at) \
                     VALUES ('s', 'user', 'keep me', 'x');",
            )
            .expect("a session with a message hanging off it");

        // The rebuild `MIGRATIONS` does not contain, handed in the way a future migration would
        // perform it.
        let rebuilt = with_foreign_keys_suspended(&mut connection, |connection| {
            let transaction = connection
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .expect("a transaction");
            transaction
                .execute_batch(
                    "CREATE TABLE sessions_new (id TEXT PRIMARY KEY, created_at TEXT NOT NULL, \
                         updated_at TEXT NOT NULL);
                     INSERT INTO sessions_new SELECT id, created_at, updated_at FROM sessions;
                     DROP TABLE sessions;
                     ALTER TABLE sessions_new RENAME TO sessions;",
                )
                .expect("the rebuild runs");
            transaction.commit().expect("and commits");
            Ok(())
        });
        rebuilt.expect("the wrapper returns cleanly");

        let survivors: i64 = connection
            .query_row("SELECT count(*) FROM messages", [], |row| row.get(0))
            .expect("count the messages");
        assert_eq!(
            survivors, 1,
            "rebuilding the parent must not cascade; with enforcement on this reads 0 and the \
             conversation is gone"
        );
        let enforcing: i64 = connection
            .query_row("PRAGMA foreign_keys", [], |row| row.get(0))
            .expect("readable");
        assert_eq!(enforcing, 1, "and enforcement is back on afterwards");
    }

    /// A store round-tripped through `sqlite3 .dump` keeps its schema and loses its version, so
    /// every step after the baseline replays over data that already has it. Plain `VACUUM` keeps
    /// the version; `.dump` does not, and that round trip is what people reach for to repair or
    /// move a database.
    ///
    /// Survivable only because `gates_become_kind_and_spec` guards each `ALTER TABLE` and returns
    /// early once `gate_command` is gone. This pins that, so the day a step is written without
    /// those guards it fails here rather than on a stranger's machine, permanently.
    ///
    /// Built at the shape before [`names_follow_the_vocabulary`], the last one that still carries
    /// the `provider_credentials` view: a store without it is classified past every step here and
    /// replays nothing, which `a_store_without_the_view_is_classified_past_the_step_that_reads_it`
    /// covers.
    #[test]
    fn a_store_that_lost_its_version_replays_without_damage() {
        let mut connection = store_as_0_42_left_it();
        stopped_before(&mut connection, NAMES_FOLLOW_THE_VOCABULARY);
        connection
            .execute(
                "INSERT INTO sessions (id, created_at, updated_at) VALUES ('s', 'now', 'now')",
                [],
            )
            .expect("a session");
        connection
            .execute(
                "INSERT INTO scheduled_jobs (id, session_id, kind, spec, prompt, gate_kind, \
                 gate_spec_json, created_at, next_fire_at) \
                 VALUES ('j', 's', 'every', '6h', 'p', 'shell', ?1, 'now', 'later')",
                [r#"{"shell":{"command":"gh pr checks"},"when":"changed"}"#],
            )
            .expect("an already-converted job");
        let mut reference = connection_for_test();
        create_for_test(&mut reference).expect("a store at head");

        // What `.dump` into a fresh database leaves: the schema, the rows, and no version.
        connection
            .execute_batch("PRAGMA user_version = 0;")
            .expect("lose the version");

        let replayed = plan(&connection).expect("classified by shape");
        assert_eq!(
            replayed.from, 1,
            "shape says the baseline is applied, which it is"
        );
        apply(&mut connection, replayed, &Context::default()).expect("the replay must not fail");

        assert_eq!(
            fingerprint(&reference),
            fingerprint(&connection),
            "the replay carries the store to head"
        );
        let (kind, spec) = gate_of(&connection, "j");
        assert_eq!(kind.as_deref(), Some("shell"));
        assert_eq!(
            spec.as_deref(),
            Some(r#"{"shell":{"command":"gh pr checks"},"when":"changed"}"#),
            "the already-converted gate is left alone rather than converted twice"
        );
    }

    /// Damage a store already carries must not block it forever. Enforcement is on for every normal
    /// write, so arranging this takes hand-editing, and refusing the migration would leave such a
    /// user with no way forward at all.
    #[test]
    fn a_dangling_reference_that_predates_the_migration_does_not_block_it() {
        let mut connection = store_as_0_42_left_it();
        // Written with enforcement off, which is the only way this row can exist.
        connection
            .execute_batch(
                "PRAGMA foreign_keys = OFF;
                 INSERT INTO scheduled_jobs (id, session_id, kind, spec, prompt, created_at, \
                     next_fire_at) \
                 VALUES ('orphan', 'no-such-session', 'every', '6h', 'p', 'now', 'later');",
            )
            .expect("an orphaned row");

        let plan = plan(&connection).expect("classified");
        apply(&mut connection, plan, &Context::default())
            .expect("the migration is not blocked by inherited damage");
        assert_eq!(
            user_version(&connection).expect("version"),
            MIGRATIONS.len() as u32
        );
    }

    /// Returning 1 asserts the whole baseline is present. The old code filled a gap silently on
    /// every open; nothing does now, so a store missing a table has to be named rather than
    /// stamped at head with the table still absent.
    #[test]
    fn a_half_built_store_is_named_rather_than_stamped_as_current() {
        let connection = store_as_0_42_left_it();
        connection
            .execute_batch("DROP TABLE background_tasks;")
            .expect("a store an interrupted first run could leave");

        let error = plan(&connection).expect_err("refused");
        let message = error.to_string();
        assert!(message.contains("background_tasks"), "{message}");
        assert!(message.contains("Nothing has been changed"), "{message}");
    }

    #[test]
    fn a_second_run_finds_nothing_to_do() {
        let mut connection = store_as_0_42_left_it();
        plant_job(&connection, "job", Some("echo hi"), Some("on-change"));
        let first = plan(&connection).expect("classified");
        apply(&mut connection, first, &Context::default()).expect("converted");
        let before = fingerprint(&connection);

        let second = plan(&connection).expect("classified again");
        assert!(!second.has_work(), "a converted store has nothing pending");
        apply(&mut connection, second, &Context::default()).expect("a no-op");
        assert_eq!(before, fingerprint(&connection), "nothing moved");
        assert_eq!(
            user_version(&connection).expect("version"),
            MIGRATIONS.len() as u32
        );
    }

    /// The store a hand-run of the retired script left behind: gates already converted, and on an
    /// early build of it, no lease columns. It has to converge here rather than be refused.
    #[test]
    fn a_store_converted_by_hand_still_reaches_head() {
        let mut connection = store_as_0_42_left_it();
        connection
            .execute_batch(
                "ALTER TABLE scheduled_jobs ADD COLUMN gate_kind TEXT;
                 ALTER TABLE scheduled_jobs ADD COLUMN gate_spec TEXT;
                 ALTER TABLE scheduled_jobs DROP COLUMN gate_command;
                 ALTER TABLE scheduled_jobs DROP COLUMN gate_fire;",
            )
            .expect("a hand conversion");
        let plan = plan(&connection).expect("classified");
        apply(&mut connection, plan, &Context::default()).expect("the lease columns still arrive");

        let columns = table_columns(&connection, "schedules").expect("columns");
        for present in ["claimed_by", "claim_expires_at", "attempts"] {
            assert!(
                columns.iter().any(|c| c == present),
                "{present} should exist"
            );
        }
    }

    #[test]
    fn a_0_41_store_is_refused_by_name_rather_than_converted() {
        let connection = connection_for_test();
        connection
            .execute_batch(
                "CREATE TABLE sessions (id TEXT PRIMARY KEY);
                 CREATE TABLE scheduled_jobs (id TEXT PRIMARY KEY, gate_command TEXT, \
                     gate_fire TEXT);",
            )
            .expect("a 0.41 shape");
        let error = plan(&connection).expect_err("0.41 is refused");
        let message = error.to_string();
        assert!(message.contains("migrate-0.41-to-0.42.py"), "{message}");
        assert!(message.contains("Nothing has been changed"), "{message}");
    }

    /// A refusal has to name the file it is about. Meka creates a store on any invocation while
    /// `config.toml` appears only once a provider is added, so a machine that ran an old Meka once
    /// and was never configured holds a store its owner has no reason to believe exists. Told only
    /// that "this store" is in the 0.41 shape, the honest reading there is that Meka is wrong about
    /// a database that was never set up.
    ///
    /// Every refusal, not only the one that prompted this: each ends with the reader going to look
    /// at a file, and a later one added without the path would be exactly as unlocatable.
    ///
    /// Matched on the file name rather than the whole path, because SQLite reports the path it
    /// opened and that is not textually the one passed on every platform.
    #[test]
    fn every_refusal_names_the_store_it_is_about() {
        // Each is the smallest shape that reaches one refusal, paired with a phrase unique to it so
        // a case that starts landing on a *different* refusal fails rather than passing by luck.
        let shapes: &[(&str, &str, &str)] = &[
            (
                "newer.db",
                "PRAGMA user_version = 999;",
                "is at schema version",
            ),
            (
                "pre-042.db",
                "CREATE TABLE sessions (id TEXT PRIMARY KEY);",
                "has tables but no `scheduled_jobs`",
            ),
            (
                "shape-041.db",
                "CREATE TABLE sessions (id TEXT PRIMARY KEY);
                 CREATE TABLE scheduled_jobs (id TEXT PRIMARY KEY, gate_command TEXT);",
                "is in the 0.41 shape",
            ),
            (
                "half-built.db",
                "CREATE TABLE sessions (id TEXT PRIMARY KEY);
                 CREATE TABLE scheduled_jobs (id TEXT PRIMARY KEY, gate_permission TEXT);",
                "is missing",
            ),
        ];

        let directory = tempfile::tempdir().expect("a temp dir");
        for (file, shape, phrase) in shapes {
            let connection = rusqlite::Connection::open(directory.path().join(file))
                .expect("a file-backed store");
            connection.execute_batch(shape).expect("the planted shape");

            let message = plan(&connection).expect_err("refused").to_string();
            assert!(
                message.contains(phrase),
                "{file} hit another refusal: {message}"
            );
            assert!(message.contains(file), "{file} must be named: {message}");
        }
    }

    /// The fallback arm, which every unit test above reaches. An in-memory store reports an empty
    /// path rather than `None`, so a bare `unwrap_or` would put the refusal's subject at the front
    /// of the sentence as nothing at all.
    #[test]
    fn a_store_with_no_path_is_still_given_a_subject() {
        let connection = connection_for_test();
        connection
            .execute_batch(
                "CREATE TABLE sessions (id TEXT PRIMARY KEY);
                 CREATE TABLE scheduled_jobs (id TEXT PRIMARY KEY, gate_command TEXT);",
            )
            .expect("a 0.41 shape");

        let message = plan(&connection).expect_err("0.41 is refused").to_string();
        assert!(
            message.contains("the session store is in the 0.41 shape"),
            "{message}"
        );
    }

    /// The whole basis for distrusting a stored `1`, pinned so it cannot quietly stop being true.
    /// If the ledger could ever stamp that value, `plan` would be second-guessing a store this
    /// build itself wrote, and the shape probe would run on every start forever.
    #[test]
    fn the_ledger_can_never_stamp_the_retired_flag() {
        assert!(
            MIGRATIONS.len() as u32 > RETIRED_INITIALIZED_FLAG,
            "`apply` stamps `MIGRATIONS.len()`, so a ledger of one step would write the same \
             number the retired schema system used as its initialized flag, and nothing could tell \
             the two apart afterwards"
        );
    }

    /// The bug [`RETIRED_INITIALIZED_FLAG`] exists for, found by running against a real store.
    ///
    /// Every Meka up to 0.41 stamped `user_version = 1` on a store it had finished initializing, so
    /// a 0.41 store in the wild carries it. Taking that at face value skipped the shape probe,
    /// which is where this refusal lives; the gate conversion then ran against a table with no
    /// `gate_permission`, dropped the columns it had read, committed, and stamped head. Reproduced
    /// end to end: every later read failed with `no such column: gate_permission`, and because the
    /// store was stamped current nothing would ever revisit it.
    #[test]
    fn a_0_41_store_carrying_the_retired_stamp_is_still_refused() {
        let connection = connection_for_test();
        connection
            .execute_batch(
                "CREATE TABLE sessions (id TEXT PRIMARY KEY);
                 CREATE TABLE scheduled_jobs (id TEXT PRIMARY KEY, gate_command TEXT, \
                     gate_fire TEXT);
                 PRAGMA user_version = 1;",
            )
            .expect("a 0.41 store as that release left one");
        let error =
            plan(&connection).expect_err("refused, not converted into something unreadable");
        assert!(
            error.to_string().contains("migrate-0.41-to-0.42.py"),
            "{error}"
        );
    }

    /// The other half: distrusting the stamp must not cost a 0.42 store its upgrade. The shape
    /// probe reaches the same answer the stamp claimed, so this one converts normally.
    #[test]
    fn a_0_42_store_carrying_the_retired_stamp_migrates_normally() {
        let mut connection = store_as_0_42_left_it();
        connection
            .execute_batch("PRAGMA user_version = 1;")
            .expect("the stamp every release up to 0.41 left");
        plant_job(&connection, "job", Some("gh pr checks"), Some("on-change"));

        let plan = plan(&connection).expect("classified by shape rather than by the stamp");
        assert_eq!(
            plan.from, 1,
            "the shape says the baseline is applied, and it is"
        );
        apply(&mut connection, plan, &Context::default()).expect("converted");
        let (kind, spec) = gate_of(&connection, "job");
        assert_eq!(kind.as_deref(), Some("shell"));
        assert!(
            spec.is_some(),
            "the gate converted rather than being left unreadable"
        );
    }

    #[test]
    fn a_store_from_a_newer_meka_is_refused_and_left_alone() {
        let mut connection = connection_for_test();
        create_for_test(&mut connection).expect("a fresh store");
        connection
            .execute_batch("PRAGMA user_version = 99;")
            .expect("a version from the future");
        let before = fingerprint(&connection);

        let error = plan(&connection).expect_err("a newer store is refused");
        assert!(error.to_string().contains("newer release"), "{error}");
        assert_eq!(before, fingerprint(&connection), "nothing was touched");
        assert_eq!(user_version(&connection).expect("version"), 99);
    }

    /// A file Meka did not write is not a store to carry forward. Every release before this one
    /// created its tables alongside whatever was already there, and so does this.
    #[test]
    fn a_database_that_is_not_a_meka_store_is_built_rather_than_refused() {
        let mut connection = connection_for_test();
        connection
            .execute_batch("CREATE TABLE placeholder (id INTEGER);")
            .expect("an unrelated table");
        let plan = plan(&connection).expect("classified as new");
        assert_eq!(
            plan.from, 0,
            "there is nothing of Meka's here to carry forward"
        );
        apply(&mut connection, plan, &Context::default()).expect("the schema is built");
        assert!(
            !table_columns(&connection, "sessions")
                .expect("columns")
                .is_empty()
        );
    }

    /// An unreadable `config.toml` must not be turned into "no profile" and stamped.
    ///
    /// The adopt step runs once and `user_version` moves with it, so a value derived from a parse
    /// error is written to every carried-forward session and never revisited: one typo, and 476
    /// sessions permanently record no profile with nothing said. "Nothing resolved" and "I could
    /// not read the file" are different answers and only the first may be adopted.
    ///
    /// The refusal is conditional on there being rows to stamp, which is what keeps `meka mcp
    /// remove` and `meka provider remove` usable: those edit the raw document through `toml_edit`
    /// and are how a user repairs such a config, so a store with nothing to migrate must still
    /// open.
    #[test]
    fn an_unreadable_config_refuses_to_stamp_carried_sessions_but_not_an_empty_store() {
        let mut carrying = store_as_0_42_left_it();
        carrying
            .execute_batch(
                "INSERT INTO sessions (id, created_at, updated_at) VALUES \
                 ('11111111-1111-4111-8111-111111111111', '2020-01-01', '2020-01-01')",
            )
            .expect("a session that predates Meka recording a provider");
        let before = fingerprint(&carrying);

        let carrying_plan = plan(&carrying).expect("classified");
        assert!(carrying_plan.has_work());
        let error = apply(
            &mut carrying,
            carrying_plan,
            &Context::on_unreadable_config(),
        )
        .expect_err("a store with rows to stamp must refuse");
        assert!(
            error.to_string().contains("config.toml"),
            "the refusal must name what has to be fixed: {error}"
        );
        assert_eq!(
            before,
            fingerprint(&carrying),
            "the store must be exactly as it was, so a later run can migrate it correctly"
        );
        assert_eq!(
            user_version(&carrying).expect("version"),
            0,
            "and the version must not move, or the step never runs again"
        );

        // Nothing to stamp, so nothing to get wrong: the repair commands keep working.
        let mut empty = store_as_0_42_left_it();
        let empty_plan = plan(&empty).expect("classified");
        apply(&mut empty, empty_plan, &Context::on_unreadable_config())
            .expect("a store with no carried sessions opens on an unreadable config");
        assert_eq!(
            user_version(&empty).expect("version"),
            MIGRATIONS.len() as u32,
            "and reaches head"
        );
    }

    /// One transaction, so a step that fails leaves the version and the tables where they were.
    /// Without this the store can end up carrying half a migration with nothing recording that.
    #[test]
    fn a_failing_step_leaves_the_store_untouched() {
        let mut connection = store_as_0_42_left_it();
        plant_job(&connection, "job", Some("gh pr checks"), Some("on-change"));
        // A store that classifies cleanly as 0.42 but that the gate conversion cannot finish: the
        // trigger aborts the `UPDATE` that writes the converted spec, after the step has already
        // added five columns. That partial state is exactly what the single transaction has to
        // undo, so forcing the failure *mid-step* is the point rather than an accident of setup.
        connection
            .execute_batch(
                "CREATE TRIGGER refuse_the_conversion BEFORE UPDATE ON scheduled_jobs \
                 BEGIN SELECT RAISE(ABORT, 'this store will not take the update'); END;",
            )
            .expect("a store the next step cannot get through");
        let before = fingerprint(&connection);

        let plan = plan(&connection).expect("classified");
        assert!(plan.has_work());
        let error = apply(&mut connection, plan, &Context::default()).expect_err("the step fails");
        assert!(
            error.to_string().contains("The store is unchanged"),
            "{error}"
        );
        assert_eq!(
            before,
            fingerprint(&connection),
            "the tables are as they were"
        );
        assert_eq!(
            user_version(&connection).expect("version"),
            0,
            "the version must not move without the schema it describes"
        );
        assert!(
            table_columns(&connection, "scheduled_jobs")
                .expect("columns")
                .iter()
                .any(|column| column == "gate_command"),
            "the columns the failed step meant to drop are still there"
        );
    }

    /// The column arrives on an existing store, and the backfill restates history without inventing
    /// any.
    ///
    /// A delivered row was announced in the same statement under the old design, so copying the
    /// stamp across is what did happen. An undelivered one was never announced, and its NULL is
    /// what lets the poller announce it once -- including an `Interrupted` task that no host ever
    /// got to report, which previously fired no `task.finished` at all.
    #[test]
    fn announcing_is_split_from_delivering_and_backfilled_from_what_happened() {
        // Seeded *before* migrating, because the backfill is about rows a previous binary wrote.
        let mut store = store_as_0_42_left_it();
        store
            .execute_batch(
                "INSERT INTO sessions (id, created_at, updated_at) VALUES ('s', 'now', 'now');
                 INSERT INTO background_tasks \
                     (id, session_id, tool_name, label, status, started_at, delivered_at) \
                     VALUES ('done', 's', 't', 'l', 'completed', 'now', 'stamped');
                 INSERT INTO background_tasks \
                     (id, session_id, tool_name, label, status, started_at, delivered_at) \
                     VALUES ('waiting', 's', 't', 'l', 'canceled', 'now', NULL);",
            )
            .expect("seed");

        let plan = plan(&store).expect("classified");
        apply(&mut store, plan, &Context::adopting(Some("p"))).expect("migrated");

        // A `.dump` round trip drops `user_version`, so every step replays over data that has it.
        let transaction = store.transaction().expect("transaction");
        background_tasks_announce_before_they_deliver(&transaction).expect("safe to run twice");
        transaction.commit().expect("commit");

        let announced = |id: &str| -> Option<String> {
            store
                .query_row(
                    "SELECT announced_at FROM background_tasks WHERE id = ?1",
                    [id],
                    |row| row.get::<_, Option<String>>(0),
                )
                .expect("read")
        };
        assert_eq!(
            announced("done").as_deref(),
            Some("stamped"),
            "a delivered row was announced at the same instant, so the stamp carries across"
        );
        assert_eq!(
            announced("waiting"),
            None,
            "an undelivered one was never announced, so the poller still owes it"
        );
    }

    /// A task an earlier Meka stopped on request recorded `cancelled`, and the reader accepts only
    /// the spelling Meka writes now. Replayed, the step finds nothing left to rewrite.
    #[test]
    fn a_task_status_spelled_with_two_ls_reads_back_as_canceled() {
        let mut store = store_as_0_42_left_it();
        store
            .execute_batch(
                "INSERT INTO sessions (id, created_at, updated_at) VALUES ('s', 'now', 'now');
                 INSERT INTO background_tasks \
                     (id, session_id, tool_name, label, status, started_at) \
                     VALUES ('stopped', 's', 't', 'l', 'cancelled', 'now');
                 INSERT INTO background_tasks \
                     (id, session_id, tool_name, label, status, started_at) \
                     VALUES ('done', 's', 't', 'l', 'completed', 'now');",
            )
            .expect("seed");

        let plan = plan(&store).expect("classified");
        apply(&mut store, plan, &Context::adopting(Some("p"))).expect("migrated");

        let status_of = |id: &str| -> String {
            store
                .query_row(
                    "SELECT status FROM background_tasks WHERE id = ?1",
                    [id],
                    |row| row.get(0),
                )
                .expect("read")
        };
        assert_eq!(
            status_of("stopped").parse::<crate::task::TaskStatus>(),
            Ok(crate::task::TaskStatus::Canceled),
            "the row reads back through the one spelling the reader accepts"
        );
        assert_eq!(
            status_of("done"),
            "completed",
            "every other status is left as it was"
        );

        // A `.dump` round trip drops `user_version`, so every step replays over data that has it.
        let rewritten = store
            .execute(BACKGROUND_TASKS_CANCELED, [])
            .expect("safe to run twice");
        assert_eq!(rewritten, 0, "a replay finds nothing left to rewrite");
    }

    /// The rename step's every door, once forward and once replayed.
    #[test]
    fn the_vocabulary_names_land_and_replay_as_a_no_op() {
        fn columns(connection: &rusqlite::Connection, table: &str) -> Vec<String> {
            connection
                .prepare("SELECT name FROM pragma_table_info(?1)")
                .expect("prepare")
                .query_map([table], |row| row.get(0))
                .expect("query")
                .collect::<rusqlite::Result<_>>()
                .expect("rows")
        }
        fn objects(connection: &rusqlite::Connection) -> Vec<String> {
            connection
                .prepare("SELECT name FROM sqlite_master WHERE name NOT LIKE 'sqlite_%' ORDER BY 1")
                .expect("prepare")
                .query_map([], |row| row.get(0))
                .expect("query")
                .collect::<rusqlite::Result<_>>()
                .expect("rows")
        }
        let mut connection = store_as_0_42_left_it();
        plant_session(&connection, "s");
        plant_message(&connection, "s", "user", "hello");
        connection
            .execute_batch(
                "INSERT INTO tool_outputs (session_id, name, content, created_at) \
                     VALUES ('s', 'out', 'c', 'now');
                 INSERT INTO background_tasks \
                     (id, session_id, tool_name, label, status, scratchpad_name, started_at) \
                     VALUES ('t', 's', 'shell_execute', 'l', 'completed', 'out', 'now');
                 INSERT INTO mcp_oauth_credentials (server_name, credentials_json, updated_at) \
                     VALUES ('docs', '{}', 'now');
                 INSERT INTO memories (name, description, recorded_at, updated_at, last_read_at) \
                     VALUES ('n', 'd', 'now', 'now', 'now');
                 UPDATE sessions SET stat_turns = 3 WHERE id = 's';",
            )
            .expect("rows in every renamed table");
        let first = plan(&connection).expect("classified");
        apply(&mut connection, first, &Context::adopting(Some("p"))).expect("migrated");

        let names = objects(&connection);
        for gone in [
            "provider_credentials",
            "tool_outputs",
            "idx_memories_rank",
            "idx_background_tasks_session_status",
        ] {
            assert!(
                !names.iter().any(|name| name == gone),
                "{gone} should be gone"
            );
        }
        for present in [
            "scratchpad_entries",
            "idx_memories_priority_created_at",
            "idx_background_tasks_session_id_status",
        ] {
            assert!(
                names.iter().any(|name| name == present),
                "{present} should exist"
            );
        }
        assert!(columns(&connection, "messages").contains(&"kind".to_string()));
        assert!(!columns(&connection, "messages").contains(&"role".to_string()));
        assert!(!columns(&connection, "memories").contains(&"last_read_at".to_string()));
        let sessions = columns(&connection, "sessions");
        assert!(
            !sessions.iter().any(|column| column.starts_with("stat_")),
            "{sessions:?}"
        );
        assert!(columns(&connection, "blobs").contains(&"size_bytes".to_string()));
        let (kind, content): (String, String) = connection
            .query_row("SELECT kind, content FROM messages", [], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .expect("the message row");
        assert_eq!(
            (kind.as_str(), content.as_str()),
            ("user_blocks", r#"[{"type":"text","text":"hello"}]"#)
        );
        let (tool, entry): (String, String) = connection
            .query_row(
                "SELECT tool, scratchpad_entry FROM background_tasks",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("the task row");
        assert_eq!((tool.as_str(), entry.as_str()), ("shell_execute", "out"));
        let server: String = connection
            .query_row("SELECT server FROM mcp_credentials", [], |row| row.get(0))
            .expect("the credential row");
        assert_eq!(server, "docs");
        let turns: i64 = connection
            .query_row("SELECT turns FROM sessions WHERE id = 's'", [], |row| {
                row.get(0)
            })
            .expect("the counter");
        assert_eq!(turns, 3);
        let entry: String = connection
            .query_row("SELECT name FROM scratchpad_entries", [], |row| row.get(0))
            .expect("the entry row");
        assert_eq!(entry, "out");
        let after = fingerprint(&connection);

        connection
            .execute_batch("PRAGMA user_version = 0;")
            .expect("the round trip that drops the version");
        let replayed = plan(&connection).expect("classified by shape");
        apply(&mut connection, replayed, &Context::adopting(Some("p")))
            .expect("the replay must not fail");
        assert_eq!(
            after,
            fingerprint(&connection),
            "a replay finds nothing left to rename"
        );
    }

    /// The reason the `provider_credentials` view could go. The frozen
    /// `sessions_name_their_provider` reads that name when no default profile resolves, and a
    /// replay from the baseline would reach it; a store without the view is classified past it
    /// instead, so the replay never starts.
    #[test]
    fn a_store_without_the_view_is_classified_past_the_step_that_reads_it() {
        let mut connection = connection_for_test();
        create_for_test(&mut connection).expect("a store at head");
        let before = fingerprint(&connection);
        // The shape a store had before the later renames, which their floors would otherwise
        // answer for.
        connection
            .execute_batch(
                "ALTER TABLE recall_entries RENAME TO prompt_history; \
                 ALTER TABLE schedules RENAME TO scheduled_jobs; PRAGMA user_version = 0;",
            )
            .expect("lose the version");

        let replayed = plan(&connection).expect("classified by shape");
        // Past the rename step, not past the ledger: the steps appended after it replay, which
        // rule 3 makes safe, and is what a store that lost its version has to pay.
        assert_eq!(
            replayed.from,
            version_after(NAMES_FOLLOW_THE_VOCABULARY).expect("the rename step is in the ledger"),
            "no `provider_credentials` object means the rename step has run"
        );
        apply(&mut connection, replayed, &Context::adopting(None))
            .expect("the inbox step replays without touching the view");
        assert_eq!(before, fingerprint(&connection));
        assert_eq!(
            user_version(&connection).expect("version"),
            MIGRATIONS.len() as u32
        );
    }

    /// A store holding `recall_entries` that lost its version is classified past the step that
    /// named the table so, since the frozen step before it would make `prompt_history` again
    /// beside it; the replay keeps the entries and leaves the head's shape.
    #[test]
    fn a_store_with_recall_entries_is_classified_past_their_rename() {
        let mut connection = connection_for_test();
        create_for_test(&mut connection).expect("a store at head");
        connection
            .execute(
                "INSERT INTO recall_entries (command_line, created_at) VALUES ('kept', 'now')",
                [],
            )
            .expect("an entry");
        let before = fingerprint(&connection);
        // The shape a store had between the two renames, which the later floor would otherwise
        // answer for.
        connection
            .execute_batch(
                "ALTER TABLE schedules RENAME TO scheduled_jobs; PRAGMA user_version = 0;",
            )
            .expect("lose the version");

        let replayed = plan(&connection).expect("classified by shape");
        assert_eq!(
            replayed.from,
            version_after(RECALL_ENTRIES_TAKE_THEIR_NAME).expect("the step is in the ledger"),
        );
        apply(&mut connection, replayed, &Context::adopting(None)).expect("the replay");
        assert_eq!(before, fingerprint(&connection));
        let kept: String = connection
            .query_row("SELECT command_line FROM recall_entries", [], |row| {
                row.get(0)
            })
            .expect("the entry stays");
        assert_eq!(kept, "kept");
    }

    /// The rename carries the entries over, and a replay over the renamed store is a no-op.
    #[test]
    fn recall_entries_take_their_name_with_their_rows() {
        let mut connection = connection_for_test();
        create_for_test(&mut connection).expect("a store at head");
        connection
            .execute_batch(
                "ALTER TABLE recall_entries RENAME TO prompt_history; \
                 INSERT INTO prompt_history (command_line, created_at) VALUES ('typed', 'now');",
            )
            .expect("the old shape");
        let transaction = connection.transaction().expect("transaction");
        recall_entries_take_their_name(&transaction).expect("the step");
        recall_entries_take_their_name(&transaction).expect("a replay");
        transaction.commit().expect("commit");
        let typed: String = connection
            .query_row("SELECT command_line FROM recall_entries", [], |row| {
                row.get(0)
            })
            .expect("the entry moved");
        assert_eq!(typed, "typed");
        let old: i64 = connection
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE name = 'prompt_history'",
                [],
                |row| row.get(0),
            )
            .expect("count");
        assert_eq!(old, 0);
    }

    /// A store holding `schedules` that lost its version is classified past the step that named
    /// the table so, since the frozen steps before it name `scheduled_jobs`; the replay keeps the
    /// schedules and leaves the head's shape.
    #[test]
    fn a_store_with_schedules_is_classified_past_their_rename() {
        let mut connection = connection_for_test();
        create_for_test(&mut connection).expect("a store at head");
        plant_session(&connection, "s");
        connection
            .execute(
                "INSERT INTO schedules (id, session_id, kind, spec, prompt, created_at, \
                 next_fire_at) VALUES ('j', 's', 'every', '1h', 'kept', 'now', 'later')",
                [],
            )
            .expect("a schedule");
        let before = fingerprint(&connection);
        connection
            .execute_batch("PRAGMA user_version = 0;")
            .expect("lose the version");

        let replayed = plan(&connection).expect("classified by shape");
        assert_eq!(
            replayed.from,
            version_after(SCHEDULES_TAKE_THEIR_NAME).expect("the step is in the ledger"),
        );
        apply(&mut connection, replayed, &Context::adopting(None)).expect("the replay");
        assert_eq!(before, fingerprint(&connection));
        let kept: String = connection
            .query_row("SELECT prompt FROM schedules", [], |row| row.get(0))
            .expect("the schedule stays");
        assert_eq!(kept, "kept");
    }

    /// The rename carries the schedules over and gives the table's indexes its name, a `scheduled`
    /// block names its schedule `schedule_id` in each kind of row that stores one, a block that
    /// already does and a call's arguments are left as they are, and a replay is a no-op.
    #[test]
    fn schedules_take_their_name_with_their_rows_indexes_and_blocks() {
        let mut connection = connection_for_test();
        create_for_test(&mut connection).expect("a store at head");
        connection
            .execute_batch(
                "ALTER TABLE schedules RENAME TO scheduled_jobs; \
                 DROP INDEX idx_schedules_next_fire_at; \
                 DROP INDEX idx_schedules_session_id; \
                 CREATE INDEX IF NOT EXISTS idx_scheduled_jobs_next_fire_at \
                     ON scheduled_jobs(next_fire_at); \
                 CREATE INDEX IF NOT EXISTS idx_scheduled_jobs_session_id \
                     ON scheduled_jobs(session_id);",
            )
            .expect("the old shape");
        plant_session(&connection, "s");
        connection
            .execute(
                "INSERT INTO scheduled_jobs (id, session_id, kind, spec, prompt, created_at, \
                 next_fire_at) VALUES ('j', 's', 'every', '1h', 'watch it', 'now', 'later')",
                [],
            )
            .expect("a schedule");
        let text = "[Scheduled job j fired now]\n\nwatch it";
        let old = serde_json::json!({"type": "scheduled", "job_id": "j", "prompt": "watch it", "text": text});
        let new = serde_json::json!({"type": "scheduled", "schedule_id": "j", "prompt": "watch it", "text": text});
        let message =
            |block: &serde_json::Value| serde_json::json!({"role": "user", "content": [block]});
        let rows = |block: &serde_json::Value| {
            vec![
                ("user_blocks", serde_json::json!([block])),
                (
                    "repair",
                    serde_json::json!({"Repair": {"replaced_count": 1, "messages": [message(block)]}}),
                ),
                (
                    "compact_boundary",
                    serde_json::json!({"CompactBoundary": {
                        "summary": {"role": "user", "content": [{"type": "summary", "text": "s"}]},
                        "checkpoint": [message(block)],
                    }}),
                ),
                (
                    "compaction_failed",
                    serde_json::json!({"CompactionFailed": {
                        "trigger": "manual", "memories_written": [], "checkpoint": [message(block)],
                    }}),
                ),
            ]
        };
        let arguments = serde_json::json!([{"type": "tool_use", "id": "t1", "name": "memory_write", "input": {"role": "user", "content": [old]}}]);
        for (kind, content) in rows(&old) {
            plant_message_of_kind(&connection, "s", kind, &content.to_string());
        }
        plant_message_of_kind(
            &connection,
            "s",
            "user_blocks",
            &serde_json::json!([new]).to_string(),
        );
        plant_message_of_kind(&connection, "s", "assistant", &arguments.to_string());

        let transaction = connection.transaction().expect("transaction");
        schedules_take_their_name(&transaction).expect("the step");
        transaction.commit().expect("commit");
        let converted = stored_messages(&connection);
        let read: Vec<(String, serde_json::Value)> = converted
            .iter()
            .map(|(kind, content)| {
                (
                    kind.clone(),
                    serde_json::from_str(content).expect("a stored event"),
                )
            })
            .collect();
        let mut expected: Vec<(String, serde_json::Value)> = rows(&new)
            .into_iter()
            .map(|(kind, content)| (kind.to_string(), content))
            .collect();
        expected.push(("user_blocks".to_string(), serde_json::json!([new])));
        expected.push(("assistant".to_string(), arguments));
        assert_eq!(read, expected);
        let prompt: String = connection
            .query_row("SELECT prompt FROM schedules WHERE id = 'j'", [], |row| {
                row.get(0)
            })
            .expect("the schedule moved");
        assert_eq!(prompt, "watch it");
        let objects = |connection: &rusqlite::Connection| -> Vec<String> {
            connection
                .prepare(
                    "SELECT name FROM sqlite_master WHERE name NOT LIKE 'sqlite_%' \
                     AND (name LIKE '%scheduled_jobs%' OR name LIKE '%schedules%') ORDER BY name",
                )
                .expect("prepare")
                .query_map([], |row| row.get(0))
                .expect("query")
                .collect::<rusqlite::Result<_>>()
                .expect("rows")
        };
        assert_eq!(objects(&connection), [
            "idx_schedules_next_fire_at",
            "idx_schedules_session_id",
            "schedules"
        ]);

        let transaction = connection.transaction().expect("transaction");
        schedules_take_their_name(&transaction).expect("a replay");
        transaction.commit().expect("commit");
        assert_eq!(
            stored_messages(&connection),
            converted,
            "a replay is a no-op"
        );
        assert_eq!(objects(&connection), [
            "idx_schedules_next_fire_at",
            "idx_schedules_session_id",
            "schedules"
        ]);
    }

    /// A call answered in the background records the task its answer named, by the whole id and
    /// with the sub-agent its row links, or by the short id once the row is gone; a result pairs
    /// with the latest call under its id, so a reused id's later inline call converts nothing; a
    /// result that records a start already is kept; and a replay changes nothing.
    #[test]
    fn background_starts_record_the_task_their_answer_named() {
        let mut connection = connection_for_test();
        create_for_test(&mut connection).expect("a store at head");
        let call = |input: serde_json::Value| {
            serde_json::json!([{"type": "tool_use", "id": "c1", "name": "shell_execute", "input": input}])
                .to_string()
        };
        let result = |text: &str, display: Option<serde_json::Value>| {
            let mut block = serde_json::json!({
                "type": "tool_result",
                "tool_use_id": "c1",
                "content": [{"type": "text", "text": text}],
                "is_error": false,
            });
            if let Some(display) = display {
                block["display"] = display;
            }
            serde_json::json!([block]).to_string()
        };
        let rows = [
            (
                "assistant",
                call(serde_json::json!({"command": "make", "background": true})),
            ),
            (
                "tool_results",
                result(
                    "Started in the background as task 7f3a1c22 (make). Use `task_list` for \
                     status.",
                    None,
                ),
            ),
            ("assistant", call(serde_json::json!({"command": "echo"}))),
            (
                "tool_results",
                result("Started in the background as task 99999999 (echo).", None),
            ),
            (
                "assistant",
                call(serde_json::json!({"command": "make", "background": true})),
            ),
            (
                "tool_results",
                result(
                    "Started in the background as task 7f3a1c22 (make).",
                    Some(serde_json::json!({"background": {"task": "kept"}})),
                ),
            ),
            (
                "assistant",
                call(serde_json::json!({"command": "make", "background": true})),
            ),
            (
                "tool_results",
                result("Started in the background as task 5a5a5a5a (make).", None),
            ),
        ];
        connection
            .execute_batch(
                "INSERT INTO sessions (id, created_at, updated_at) VALUES ('s', 'then', 'then'); \
                 INSERT INTO background_tasks (id, session_id, tool, label, status, started_at, \
                     subagent_id) \
                 VALUES ('7f3a1c22-0000-4000-8000-000000000000', 's', 'agent_spawn', 'make', \
                     'completed', 'then', '3e9b51d0-0000-4000-8000-000000000000');",
            )
            .expect("a session and its task");
        for (id, (kind, content)) in (1_i64..).zip(&rows) {
            connection
                .execute(
                    "INSERT INTO messages (id, session_id, kind, content, created_at) \
                     VALUES (?1, 's', ?2, ?3, 'then')",
                    rusqlite::params![id, kind, content],
                )
                .expect("a row");
        }
        let starts = |connection: &rusqlite::Connection| -> Vec<serde_json::Value> {
            connection
                .prepare("SELECT content FROM messages WHERE kind = 'tool_results' ORDER BY id")
                .expect("prepare")
                .query_map([], |row| row.get::<_, String>(0))
                .expect("query")
                .map(|content| {
                    let blocks: serde_json::Value =
                        serde_json::from_str(&content.expect("row")).expect("json");
                    blocks[0]["display"]["background"].clone()
                })
                .collect()
        };
        let transaction = connection.transaction().expect("transaction");
        background_starts_record_their_task(&transaction).expect("the step");
        let converted = starts(&transaction);
        assert_eq!(converted, [
            serde_json::json!({
                "task": "7f3a1c22-0000-4000-8000-000000000000",
                "subagent": "3e9b51d0-0000-4000-8000-000000000000",
            }),
            serde_json::Value::Null,
            serde_json::json!({"task": "kept"}),
            serde_json::json!({"task": "5a5a5a5a"}),
        ]);
        background_starts_record_their_task(&transaction).expect("a replay");
        assert_eq!(starts(&transaction), converted);

        let mut archive = serde_json::json!({
            "format_version": ARCHIVE_FORMAT_0_90,
            "sessions": [{"events": rows.iter().map(|(kind, content)| {
                let role = if *kind == "assistant" { "assistant" } else { "user" };
                let content: serde_json::Value = serde_json::from_str(content).expect("json");
                serde_json::json!({"event": {"Append": {"role": role, "content": content}}})
            }).collect::<Vec<_>>()}],
        });
        assert!(bring_archive_forward(
            &mut archive,
            u64::from(crate::store::export::SESSION_EXPORT_FORMAT_VERSION)
        ));
        let events = &archive["sessions"][0]["events"];
        assert_eq!(
            events[1]["event"]["Append"]["content"][0]["display"]["background"],
            serde_json::json!({"task": "7f3a1c22"}),
            "an archive carries no task rows, so no sub-agent"
        );
        assert!(events[3]["event"]["Append"]["content"][0]["display"].is_null());
    }

    /// 0.92 records replies as returned: a person's `user` row becomes one text block, a thinking
    /// block's text the one part it was, and the sentence Meka wrote in place of a reply of no
    /// words goes, the stop it named kept in the reply's record, as a turn's last reply keeps its
    /// turn's class. A sentence beside other words or a call is not one Meka wrote alone, and
    /// stays. A replay finds nothing left to do.
    #[test]
    fn replies_are_recorded_as_returned_in_every_place_and_a_look_alike_stays() {
        let mut connection = connection_for_test();
        create_for_test(&mut connection).expect("a store at head");
        let text = |text: &str| serde_json::json!({"type": "text", "text": text});
        let sealed = serde_json::json!({"type": "thinking", "thinking": "s",
            "opaque": {"type": "sealed", "encrypted_content": "E", "origin": null}});
        let plain = serde_json::json!({"type": "thinking", "thinking": "r"});
        let call =
            serde_json::json!({"type": "tool_use", "id": "c1", "name": "file_read", "input": {}});
        let rows: Vec<(&str, String, Option<&str>)> = vec![
            ("user", "hello".to_string(), None),
            (
                "assistant",
                serde_json::json!([
                    sealed,
                    text("[The model returned an empty response (stop reason: pause_turn).]"),
                ])
                .to_string(),
                None,
            ),
            (
                "assistant",
                serde_json::json!([text("[The model declined to respond to this request.]")])
                    .to_string(),
                None,
            ),
            (
                "assistant",
                serde_json::json!([
                    text("[The model returned an empty response.]"),
                    text("more")
                ])
                .to_string(),
                None,
            ),
            (
                "assistant",
                serde_json::json!([text("[The model returned an empty response.]"), call])
                    .to_string(),
                None,
            ),
            (
                "repair",
                serde_json::json!({"Repair": {"replaced_count": 1, "messages": [
                    {"role": "assistant", "content": [plain, text("kept")]},
                ]}})
                .to_string(),
                None,
            ),
            (
                "assistant",
                serde_json::json!([text("the end")]).to_string(),
                Some("t1"),
            ),
            (
                "assistant",
                serde_json::json!([text(
                    "[The model returned an empty response (stop reason: \
                     model_context_window_exceeded).]"
                )])
                .to_string(),
                None,
            ),
            (
                "assistant",
                serde_json::json!([text("an answer")]).to_string(),
                Some("t2"),
            ),
            (
                "assistant",
                serde_json::json!([text("the end")]).to_string(),
                None,
            ),
        ];
        connection
            .execute_batch(
                "INSERT INTO sessions (id, created_at, updated_at) VALUES ('s', 'then', 'then');
                 INSERT INTO turns (id, session_id, source, started_at, status, stop_reason)
                 VALUES ('t1', 's', 'client', 'then', 'succeeded', 'max_tokens'),
                        ('t2', 's', 'client', 'then', 'succeeded', 'end_turn');",
            )
            .expect("a session and its turns");
        for (id, (kind, content, turn)) in (1_i64..).zip(&rows) {
            connection
                .execute(
                    "INSERT INTO messages (id, session_id, kind, content, created_at, turn_id) \
                     VALUES (?1, 's', ?2, ?3, 'then', ?4)",
                    rusqlite::params![id, kind, content, turn],
                )
                .expect("a row");
        }
        connection
            .execute("UPDATE messages SET copy_of = 7 WHERE id = 10", [])
            .expect("a kept copy of the turn's last reply");
        let read = |connection: &rusqlite::Connection| -> Vec<(String, serde_json::Value, Option<String>)> {
            connection
                .prepare("SELECT kind, content, reply FROM messages ORDER BY id")
                .expect("prepare")
                .query_map([], |row| {
                    let content: String = row.get(1)?;
                    Ok((
                        row.get(0)?,
                        serde_json::from_str(&content).unwrap_or(serde_json::Value::String(content)),
                        row.get(2)?,
                    ))
                })
                .expect("query")
                .collect::<rusqlite::Result<_>>()
                .expect("rows")
        };
        let transaction = connection.transaction().expect("transaction");
        replies_are_recorded_as_returned(&transaction).expect("the step");
        let recorded = read(&transaction);
        assert_eq!(
            (recorded[0].0.as_str(), &recorded[0].1),
            ("user_blocks", &serde_json::json!([text("hello")]))
        );
        assert_eq!(
            recorded[1].1,
            serde_json::json!([{"type": "thinking",
                "opaque": {"type": "sealed", "encrypted_content": "E", "origin": null},
                "parts": [{"kind": "summary", "text": "s"}]}])
        );
        assert_eq!(
            recorded[1]
                .2
                .as_deref()
                .map(|reply| serde_json::from_str::<serde_json::Value>(reply).expect("json")),
            Some(serde_json::json!({"stop": {"reason": "unknown", "word": "pause_turn"}}))
        );
        assert_eq!(recorded[2].1, serde_json::json!([]));
        assert_eq!(
            recorded[2]
                .2
                .as_deref()
                .map(|reply| serde_json::from_str::<serde_json::Value>(reply).expect("json")),
            Some(serde_json::json!({"stop": {"reason": "refusal"}})),
            "a sentence that named a stop's class keeps it"
        );
        assert_eq!(
            recorded[3].1,
            serde_json::from_str::<serde_json::Value>(&rows[3].1).expect("json")
        );
        assert_eq!(
            recorded[4].1,
            serde_json::from_str::<serde_json::Value>(&rows[4].1).expect("json")
        );
        assert_eq!(
            recorded[5].1["Repair"]["messages"][0]["content"][0],
            serde_json::json!({"type": "thinking", "parts": [{"kind": "reasoning", "text": "r"}]})
        );
        assert_eq!(
            recorded[6]
                .2
                .as_deref()
                .map(|reply| serde_json::from_str::<serde_json::Value>(reply).expect("json")),
            Some(serde_json::json!({"stop": {"reason": "max_tokens"}})),
            "a turn's last reply stopped as its turn did"
        );
        let record_of = |index: usize| {
            recorded[index]
                .2
                .as_deref()
                .map(|reply| serde_json::from_str::<serde_json::Value>(reply).expect("json"))
        };
        assert_eq!(
            record_of(7),
            Some(serde_json::json!({"stop": {"reason": "context_window",
                "word": "model_context_window_exceeded"}})),
            "a word this release classes is recorded under its class"
        );
        assert_eq!(
            record_of(8),
            None,
            "an `end_turn` turn row says nothing of how its reply stopped"
        );
        assert_eq!(record_of(9), record_of(6), "a kept copy stands for its row");
        replies_are_recorded_as_returned(&transaction).expect("a replay");
        assert_eq!(
            read(&transaction),
            recorded,
            "a replay finds nothing left to do"
        );

        let mut archive = serde_json::json!({
            "format_version": ARCHIVE_FORMAT_0_92_DEVELOPMENT,
            "sessions": [{
                "turns": [{"id": "t1", "status": "succeeded", "stop_reason": "refusal"},
                    {"id": "t2", "status": "succeeded", "stop_reason": "end_turn"}],
                "events": [
                    {"at": "then", "turn_id": "t1", "event": {"Append": {"role": "assistant",
                        "content": [plain_for_archive(), text("[The model returned an empty response (stop reason: odd).]")]}}},
                    {"at": "then", "turn_id": "t1", "event": {"Append": {"role": "assistant",
                        "content": [text("the answer")]}}},
                    {"at": "then", "turn_id": "t2", "event": {"Append": {"role": "assistant",
                        "content": [text("another")]}}},
                    {"at": "then", "copy_of": 1, "event": {"Append": {"role": "assistant",
                        "content": [text("the answer")]}}},
                    {"at": "then", "event": {"Append": {"role": "assistant", "content": [
                        text("[The model reached its output limit before producing a response.]")]}}},
                    {"at": "then", "event": {"Append": {"role": "assistant", "content": [
                        text("[The model returned an empty response.]")]}}},
                ],
            }],
        });
        assert!(bring_archive_forward(
            &mut archive,
            ARCHIVE_FORMAT_0_92_DEVELOPMENT + 1
        ));
        let events = &archive["sessions"][0]["events"];
        assert_eq!(
            events[0]["event"]["Append"]["content"],
            serde_json::json!([{"type": "thinking", "parts": [{"kind": "reasoning", "text": "r"}]}])
        );
        assert_eq!(
            events[0]["reply"],
            serde_json::json!({"stop": {"reason": "unknown", "word": "odd"}})
        );
        assert_eq!(
            events[1]["reply"],
            serde_json::json!({"stop": {"reason": "refusal"}})
        );
        assert_eq!(events[2].get("reply"), None, "an `end_turn` says nothing");
        assert_eq!(
            events[3]["reply"], events[1]["reply"],
            "a kept copy stands for its row"
        );
        assert_eq!(
            (
                &events[4]["event"]["Append"]["content"],
                &events[4]["reply"]
            ),
            (
                &serde_json::json!([]),
                &serde_json::json!({"stop": {"reason": "max_tokens"}})
            )
        );
        assert_eq!(
            (
                &events[5]["event"]["Append"]["content"],
                events[5].get("reply")
            ),
            (&serde_json::json!([]), None),
            "a sentence that named no stop leaves no record"
        );
    }

    fn plain_for_archive() -> serde_json::Value {
        serde_json::json!({"type": "thinking", "thinking": "r"})
    }

    /// The step types what Meka wrote as text, in every wording a release wrote it and wherever
    /// it sits: a note in a user message, glued onto a flattened row's words or its own block; a
    /// note, a caption ahead of its image, a large output's reference and an appended schema note
    /// in a result; a call that did not parse or that a refused request emptied; a summary in a
    /// boundary or a pre-boundary row. A person's look-alike, a caption with no image after it and
    /// the model's own words are left; a replay changes nothing; an archive at 0.91's format comes
    /// forward the same way.
    #[test]
    fn meka_s_own_content_is_typed_in_every_wording_and_place() {
        let mut connection = connection_for_test();
        create_for_test(&mut connection).expect("a store at head");
        let note = |text: &str| serde_json::json!({"type": "text", "text": text});
        let result = |items: serde_json::Value| {
            serde_json::json!([{
                "type": "tool_result", "tool_use_id": "c1", "content": items, "is_error": false,
            }])
            .to_string()
        };
        let call = |input: serde_json::Value| serde_json::json!({"type": "tool_use", "id": "c1", "name": "file_read", "input": input});
        let image = serde_json::json!({"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "QUJD"}});
        let rows: Vec<(&str, String)> = vec![
            (
                "user",
                "look at this[meka] An image attached to this message was removed because the \
                 provider refused it: too big."
                    .to_string(),
            ),
            (
                "user",
                "[Conversation summary from session compaction]\n\nwhat came before".to_string(),
            ),
            (
                "user",
                "[meka harness] what does this label mean?".to_string(),
            ),
            (
                "user_blocks",
                serde_json::json!([
                    {"type": "turn_context", "text": "<context/>"},
                    note("words"),
                    note(
                        "[meka harness] An image attached to this message was removed because \
                         the provider rejected it: too big."
                    ),
                ])
                .to_string(),
            ),
            (
                "tool_results",
                result(serde_json::json!([
                    note(
                        "output\n\n[meka harness] Called without loading its schema. These \
                         documented parameters were omitted:\n  limit"
                    ),
                    note("[Image: a.png]"),
                    image.clone(),
                    note("[Image: b.png]"),
                    note(
                        "[meka] The provider refused this tool result, so its non-text content \
                         was removed to keep the conversation usable: r. Do not repeat this call \
                         unchanged."
                    ),
                    note(
                        "<large-output name=\"shell_execute_a_1\" size=\"40000\">\nOutput too \
                         large (39.1 KiB). Read it with `scratchpad_read`.\n\nPreview (first 5 \
                         bytes):\nhello\n...\n</large-output>"
                    ),
                    note(
                        "<large-output name=\"old\" size=\"9\">\nOutput too large.\n\nPreview \
                         (first 4 characters):\nhéy\n...\n</large-output>"
                    ),
                    note("[image redacted to fit request size budget]"),
                ])),
            ),
            (
                "assistant",
                serde_json::json!([
                    note("[meka harness] Called without loading its schema, I think"),
                    call(
                        serde_json::json!({"_meka_invalid_arguments": "invalid JSON arguments: x"})
                    ),
                    call(
                        serde_json::json!({"_agsh_invalid_arguments": "invalid JSON arguments: y"})
                    ),
                    call(serde_json::json!({
                        "[meka harness]": "arguments removed; they are quoted in this call's result"
                    })),
                    call(serde_json::json!({"path": "notes.md"})),
                ])
                .to_string(),
            ),
            (
                "repair",
                serde_json::json!({"Repair": {"replaced_count": 1, "messages": [{
                    "role": "user",
                    "content": [note(
                        "[meka harness] An image here was removed: it is declared image/png but \
                         the bytes are something else, which the provider refuses."
                    )],
                }]}})
                .to_string(),
            ),
            (
                "compact_boundary",
                serde_json::json!({"CompactBoundary": {
                    "summary": {"role": "user", "content": [note(
                        "[Conversation summary from session compaction]\n\nthe summary"
                    )]},
                    "replaced_count": 2,
                    "loaded_tools_snapshot": [],
                    "checklist_snapshot": {"items": []},
                    "trigger": "manual",
                    "source": "summarizer",
                    "memories_written": [],
                    "kept_recent": true,
                    "checkpoint": [],
                    "written_summary": "the summary",
                }})
                .to_string(),
            ),
            (
                "user_blocks",
                serde_json::json!([
                    note("[Conversation summary from session compaction]\n\nthe summary"),
                    {"type": "inbox", "text": "[Message from bot]\nhi", "body": "hi"},
                ])
                .to_string(),
            ),
            (
                "tool_results",
                result(serde_json::json!([note(
                    "it said:\n\n[meka harness] Called without loading its schema. quoted\n\n\
                     [meka harness] Called without loading its schema. These documented \
                     parameters were omitted:\n  limit"
                )])),
            ),
        ];
        connection
            .execute_batch(
                "INSERT INTO sessions (id, created_at, updated_at) VALUES ('s', 'then', 'then');",
            )
            .expect("a session");
        for (id, (kind, content)) in (1_i64..).zip(&rows) {
            connection
                .execute(
                    "INSERT INTO messages (id, session_id, kind, content, created_at) \
                     VALUES (?1, 's', ?2, ?3, 'then')",
                    rusqlite::params![id, kind, content],
                )
                .expect("a row");
        }
        let read = |connection: &rusqlite::Connection| -> Vec<(String, String)> {
            connection
                .prepare("SELECT kind, content FROM messages ORDER BY id")
                .expect("prepare")
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
                .expect("query")
                .collect::<rusqlite::Result<_>>()
                .expect("rows")
        };
        let json =
            |content: &str| -> serde_json::Value { serde_json::from_str(content).expect("json") };
        let harness_note = |text: &str| serde_json::json!({"type": "harness_note", "note": text});
        let transaction = connection.transaction().expect("transaction");
        meka_s_own_content_is_typed(&transaction).expect("the step");
        let typed = read(&transaction);

        assert_eq!(typed[0].0, "user_blocks", "a glued note makes blocks");
        assert_eq!(
            json(&typed[0].1),
            serde_json::json!([
                note("look at this"),
                harness_note(
                    "An image attached to this message was removed because the provider refused \
                     it: too big."
                ),
            ])
        );
        assert_eq!(
            json(&typed[1].1),
            serde_json::json!([{
                "type": "summary",
                "text": "[Conversation summary from session compaction]\n\nwhat came before",
            }])
        );
        assert_eq!(
            typed[2],
            (rows[2].0.to_string(), rows[2].1.clone()),
            "a person's look-alike is theirs"
        );
        assert_eq!(
            json(&typed[3].1)[2],
            harness_note(
                "An image attached to this message was removed because the provider rejected \
                 it: too big."
            )
        );
        assert_eq!(
            json(&typed[4].1)[0]["content"],
            serde_json::json!([
                note("output"),
                harness_note(
                    "Called without loading its schema. These documented parameters were \
                     omitted:\n  limit"
                ),
                {"type": "image_caption", "caption": "Image: a.png"},
                image,
                note("[Image: b.png]"),
                harness_note(
                    "The provider refused this tool result, so its non-text content was removed \
                     to keep the conversation usable: r. Do not repeat this call unchanged."
                ),
                {
                    "type": "large_output",
                    "scratchpad_entry": "shell_execute_a_1",
                    "size_bytes": 40000,
                    "preview": "hello",
                },
                {"type": "large_output", "scratchpad_entry": "old", "size_bytes": 9, "preview": "héy"},
                harness_note(BUDGET_NOTE_0_92),
            ])
        );
        let calls = json(&typed[5].1);
        assert_eq!(
            calls[0],
            note("[meka harness] Called without loading its schema, I think"),
            "the model's words are its own"
        );
        assert_eq!(calls[1]["input"], serde_json::json!({}));
        assert_eq!(
            calls[1]["unparsed"],
            serde_json::json!({"error": "invalid JSON arguments: x"})
        );
        assert_eq!(
            calls[2]["unparsed"],
            serde_json::json!({"error": "invalid JSON arguments: y"})
        );
        assert_eq!(calls[3]["input"], serde_json::json!({}));
        assert!(calls[3].get("unparsed").is_none());
        assert_eq!(calls[4]["input"], serde_json::json!({"path": "notes.md"}));
        assert_eq!(
            json(&typed[6].1)["Repair"]["messages"][0]["content"],
            serde_json::json!([harness_note(
                "An image here was removed: it is declared image/png but the bytes are something \
                 else, which the provider refuses."
            )])
        );
        assert_eq!(
            json(&typed[7].1)["CompactBoundary"]["summary"]["content"],
            serde_json::json!([{
                "type": "summary",
                "text": "[Conversation summary from session compaction]\n\nthe summary",
            }])
        );
        assert_eq!(
            json(&typed[8].1)[0]["type"],
            "summary",
            "a summary an interrupt joined its arrivals onto"
        );
        assert_eq!(
            json(&typed[9].1)[0]["content"],
            serde_json::json!([
                {"type": "text", "text": "it said:\n\n[meka harness] Called without loading its \
                    schema. quoted"},
                {"type": "harness_note", "note": "Called without loading its schema. These \
                    documented parameters were omitted:\n  limit"},
            ]),
            "the last note splits off, the quoted one stays the tool's"
        );
        meka_s_own_content_is_typed(&transaction).expect("a replay");
        assert_eq!(read(&transaction), typed, "a replay changes nothing");

        let mut archive = serde_json::json!({
            "format_version": ARCHIVE_FORMAT_0_91,
            "sessions": [{"events": [
                {"event": {"Append": {"role": "user", "content": [note(&rows[0].1)]}}},
                {"event": {"Append": {"role": "assistant", "content": json(&rows[5].1)}}},
            ]}],
        });
        assert!(bring_archive_forward(
            &mut archive,
            u64::from(crate::store::export::SESSION_EXPORT_FORMAT_VERSION)
        ));
        let events = &archive["sessions"][0]["events"];
        assert_eq!(events[0]["event"]["Append"]["content"], json(&typed[0].1));
        assert_eq!(events[1]["event"]["Append"]["content"], calls);
    }

    /// The note the step writes where the budget took an image out is the one the replay computes
    /// today, so a kept copy equals the view an archive's import recomputes. A change to the note
    /// is a change to stored data, and wants a step of its own.
    #[test]
    fn the_budget_note_a_step_writes_is_the_one_the_replay_computes() {
        assert_eq!(BUDGET_NOTE_0_92, crate::conversation::BUDGET_REDACTION_NOTE);
    }

    /// The step gives every copy a compaction kept, a copy of a copy included, the turn and the
    /// time of the row its chain starts from, or where a row on the chain says it was said; leaves
    /// a copy that says already as it is, and one linked up the log saying nothing; and a replay
    /// changes nothing else.
    #[test]
    fn kept_copies_say_where_they_were_said_from_the_row_they_stand_for() {
        let mut connection = connection_for_test();
        create_for_test(&mut connection).expect("a store at head");
        connection
            .execute_batch(
                "DROP INDEX idx_messages_said_turns; \
                 ALTER TABLE messages DROP COLUMN said_turn_id; \
                 ALTER TABLE messages DROP COLUMN said_at; \
                 INSERT INTO sessions (id, created_at, updated_at) VALUES ('s', 'then', 'then'); \
                 INSERT INTO messages (id, session_id, kind, content, created_at, turn_id) \
                     VALUES (1, 's', 'user', 'kept', 'when it was said', 'the turn'); \
                 INSERT INTO messages (id, session_id, kind, content, created_at, turn_id) \
                     VALUES (2, 's', 'compact_boundary', '{}', 'later', 'compacting'); \
                 INSERT INTO messages (id, session_id, kind, content, created_at, turn_id, copy_of) \
                     VALUES (3, 's', 'user', 'kept', 'later', 'compacting', 1); \
                 INSERT INTO messages (id, session_id, kind, content, created_at, turn_id) \
                     VALUES (4, 's', 'compact_boundary', '{}', 'later still', 'again'); \
                 INSERT INTO messages (id, session_id, kind, content, created_at, turn_id, copy_of) \
                     VALUES (5, 's', 'user', 'kept', 'later still', 'again', 3);",
            )
            .expect("the old shape");
        let said = |connection: &rusqlite::Connection| -> Vec<(Option<String>, Option<String>)> {
            connection
                .prepare("SELECT said_turn_id, said_at FROM messages ORDER BY id")
                .expect("prepare")
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
                .expect("query")
                .collect::<rusqlite::Result<_>>()
                .expect("rows")
        };
        let says = |turn: &str, at: &str| (Some(turn.to_string()), Some(at.to_string()));
        let transaction = connection.transaction().expect("transaction");
        kept_copies_say_where_they_were_said(&transaction).expect("the step");
        assert_eq!(said(&transaction), [
            (None, None),
            (None, None),
            says("the turn", "when it was said"),
            (None, None),
            says("the turn", "when it was said"),
        ]);
        transaction
            .execute_batch(
                "UPDATE messages SET said_turn_id = 'by hand', said_at = 'by hand' WHERE id = 5; \
                 INSERT INTO messages (id, session_id, kind, content, created_at, turn_id, copy_of) \
                     VALUES (6, 's', 'user', 'kept', 'last', 'last', 5); \
                 INSERT INTO messages (id, session_id, kind, content, created_at, turn_id, copy_of) \
                     VALUES (7, 's', 'user', 'ahead', 'last', 'last', 8); \
                 INSERT INTO messages (id, session_id, kind, content, created_at, turn_id) \
                     VALUES (8, 's', 'user', 'ahead', 'last', 'last');",
            )
            .expect("a copy that says already, a copy of it, and a link up the log");
        kept_copies_say_where_they_were_said(&transaction).expect("a replay");
        transaction.commit().expect("commit");
        assert_eq!(said(&connection), [
            (None, None),
            (None, None),
            says("the turn", "when it was said"),
            (None, None),
            says("by hand", "by hand"),
            says("by hand", "by hand"),
            (None, None),
            (None, None),
        ]);
    }

    /// The step moves the `type` of every inbox item's recorded error to the new namespace and
    /// leaves the rest of the object as it was, the same words quoted inside a `detail` included;
    /// a replay changes nothing.
    #[test]
    fn inbox_errors_name_their_type_under_the_new_namespace() {
        let mut connection = connection_for_test();
        create_for_test(&mut connection).expect("a store at head");
        let quoted = r#"{"detail":"it said \"type\":\"https://meka.run/errors/x\"","status":500,"type":"https://meka.run/errors/internal"}"#;
        connection
            .execute(
                "INSERT INTO sessions (id, created_at, updated_at) VALUES ('s', 'then', 'then')",
                [],
            )
            .expect("a session");
        for (id, last_error) in [
            (
                "deferred",
                Some(r#"{"status":503,"type":"https://meka.run/errors/provider-exhausted"}"#),
            ),
            ("quoted", Some(quoted)),
            (
                "moved",
                Some(r#"{"type":"https://meka.bot/errors/provider"}"#),
            ),
            ("waiting", None),
        ] {
            connection
                .execute(
                    "INSERT INTO inbox_items (id, session_id, class, source, body, created_at, \
                     last_error) VALUES (?1, 's', 'steer', 'api', 'hi', 'then', ?2)",
                    rusqlite::params![id, last_error],
                )
                .expect("an item");
        }
        let recorded = |connection: &rusqlite::Connection| -> Vec<Option<String>> {
            connection
                .prepare("SELECT last_error FROM inbox_items ORDER BY rowid")
                .expect("prepare")
                .query_map([], |row| row.get(0))
                .expect("query")
                .collect::<rusqlite::Result<_>>()
                .expect("rows")
        };
        let expected = [
            Some(
                r#"{"status":503,"type":"https://meka.bot/errors/provider-exhausted"}"#.to_string(),
            ),
            Some(quoted.replace(
                r#""type":"https://meka.run/errors/internal""#,
                r#""type":"https://meka.bot/errors/internal""#,
            )),
            Some(r#"{"type":"https://meka.bot/errors/provider"}"#.to_string()),
            None,
        ];
        let transaction = connection.transaction().expect("transaction");
        inbox_errors_name_their_type_under_meka_bot(&transaction).expect("the step");
        assert_eq!(recorded(&transaction), expected);
        inbox_errors_name_their_type_under_meka_bot(&transaction).expect("a replay");
        transaction.commit().expect("commit");
        assert_eq!(recorded(&connection), expected);
    }

    /// The step gives every item the columns a fire is told by and the index a schedule's waiting
    /// fire is found by; an item written before names no schedule, and a replay changes nothing.
    #[test]
    fn inbox_items_take_the_columns_a_fire_is_told_by_and_replay_as_a_no_op() {
        let mut connection = store_as_0_42_left_it();
        stopped_before(&mut connection, "inbox_items_name_their_schedule");
        connection
            .execute_batch(
                "INSERT INTO sessions (id, created_at, updated_at) VALUES ('s', 'then', 'then');
                 INSERT INTO inbox_items (id, session_id, class, source, body, created_at) \
                 VALUES ('sent', 's', 'steer', 'api', 'hi', 'then');",
            )
            .expect("an item written before");
        let shape = |connection: &rusqlite::Connection| {
            let columns: Vec<(String, String)> = connection
                .prepare(
                    "SELECT name, type FROM pragma_table_info('inbox_items') \
                     WHERE name IN ('schedule_id', 'gate_output', 'occurrences', 'due_at', \
                     'fired_at') ORDER BY name",
                )
                .expect("prepare")
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
                .expect("query")
                .collect::<rusqlite::Result<_>>()
                .expect("columns");
            let indexed: i64 = connection
                .query_row(
                    "SELECT count(*) FROM sqlite_master WHERE type = 'index' \
                     AND name = 'idx_inbox_items_schedule_id'",
                    [],
                    |row| row.get(0),
                )
                .expect("the index");
            let named: i64 = connection
                .query_row(
                    "SELECT count(*) FROM inbox_items WHERE schedule_id IS NULL \
                     AND gate_output IS NULL AND occurrences IS NULL AND due_at IS NULL \
                     AND fired_at IS NULL",
                    [],
                    |row| row.get(0),
                )
                .expect("the item");
            (columns, indexed, named)
        };
        let expected = (
            [
                ("due_at", "TEXT"),
                ("fired_at", "TEXT"),
                ("gate_output", "TEXT"),
                ("occurrences", "INTEGER"),
                ("schedule_id", "TEXT"),
            ]
            .map(|(name, kind)| (name.to_string(), kind.to_string()))
            .to_vec(),
            1,
            1,
        );
        let transaction = connection.transaction().expect("transaction");
        inbox_items_name_their_schedule(&transaction).expect("the step");
        assert_eq!(shape(&transaction), expected);
        inbox_items_name_their_schedule(&transaction).expect("a replay");
        transaction.commit().expect("commit");
        assert_eq!(shape(&connection), expected);
    }

    /// An archive from before 0.89 has each copy a compaction kept, a copy of a copy included,
    /// say the turn and the time of the event its chain starts from.
    #[test]
    fn an_older_archive_s_copies_say_where_they_were_said() {
        let mut document = serde_json::json!({"sessions": [{"events": [
            {"at": "when it was said", "turn_id": "the turn", "copy_of": null},
            {"at": "later", "turn_id": "compacting", "copy_of": 0},
            {"at": "later still", "turn_id": null, "copy_of": 1},
            {"at": "unkept", "turn_id": "another", "copy_of": null},
        ]}]});
        say_where_kept_copies_were_said_0_89(&mut document);
        let said: Vec<(serde_json::Value, serde_json::Value)> = document["sessions"][0]["events"]
            .as_array()
            .expect("events")
            .iter()
            .map(|event| (event["said_turn_id"].clone(), event["said_at"].clone()))
            .collect();
        let null = serde_json::Value::Null;
        assert_eq!(said, [
            (null.clone(), null.clone()),
            ("the turn".into(), "when it was said".into()),
            ("the turn".into(), "when it was said".into()),
            (null.clone(), null),
        ]);
    }

    /// 0.76's steps rename the two columns with their data intact, restate every spec in the
    /// three scope fields, the first writable root the working directory and the rest the
    /// additional workspace directories, the readable roots the additional readable directories
    /// beside the row's directory, a bare spec staying bare and an empty or null old key dropped,
    /// and stamp `host` on every spec that names no network while one that does is left alone,
    /// and `null` for each allow-list a spec lacks while one it has is kept. A replay over the
    /// converted store changes nothing.
    #[tokio::test]
    async fn sessions_name_their_working_directory_renames_the_columns_and_restates_every_spec() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("meka.db");
        let specs = [
            (
                "a",
                r#"{"permission":"workspace","writable_roots":["/w/a","/w/b"]}"#,
                serde_json::json!({
                    "permission": "workspace",
                    "working_directory": "/w/a",
                    "additional_workspace_directories": ["/w/b"],
                    "network": "host",
                    "allowed_servers": null,
                    "allowed_tools": null,
                }),
            ),
            (
                "b",
                r#"{"permission":"read","readable_roots":["/r"]}"#,
                serde_json::json!({
                    "permission": "read",
                    "working_directory": "/w",
                    "additional_readable_directories": ["/r"],
                    "network": "host",
                    "allowed_servers": null,
                    "allowed_tools": null,
                }),
            ),
            (
                "c",
                r#"{"permission":"read"}"#,
                serde_json::json!({
                    "permission": "read", "network": "host",
                    "allowed_servers": null, "allowed_tools": null,
                }),
            ),
            (
                "d",
                r#"{"permission":"read","writable_roots":[],"readable_roots":null}"#,
                serde_json::json!({
                    "permission": "read", "network": "host",
                    "allowed_servers": null, "allowed_tools": null,
                }),
            ),
            (
                "e",
                r#"{"permission":"read","network":"none","allowed_tools":["file_read"]}"#,
                serde_json::json!({
                    "permission": "read", "network": "none",
                    "allowed_servers": null, "allowed_tools": ["file_read"],
                }),
            ),
        ];
        {
            let mut connection = rusqlite::Connection::open(&path).expect("open");
            connection
                .execute_batch(BASELINE_0_42)
                .expect("the baseline builds");
            stopped_before(&mut connection, "sessions_name_their_working_directory");
            for (id, spec, _) in &specs {
                plant_session(&connection, id);
                connection
                    .execute(
                        "UPDATE sessions SET cwd = '/w', additional_roots_json = '[\"/w/x\"]', \
                         subagent_spec_json = ?1 WHERE id = ?2",
                        rusqlite::params![spec, id],
                    )
                    .expect("a spec on a row that recorded its directory");
            }
        }

        crate::store::Store::open(
            Some(&path),
            &Context::default(),
            crate::clock::Clock::system(),
        )
        .await
        .expect("the store migrates on open");

        let mut connection = rusqlite::Connection::open(&path).expect("reopen");
        let columns = table_columns(&connection, "sessions").expect("columns");
        assert!(
            columns.iter().any(|column| column == "working_directory")
                && columns
                    .iter()
                    .any(|column| column == "additional_workspace_directories_json")
                && !columns
                    .iter()
                    .any(|column| column == "cwd" || column == "additional_roots_json"),
            "{columns:?}"
        );
        let stored = |connection: &rusqlite::Connection, id: &str| -> (String, String, String) {
            connection
                .query_row(
                    "SELECT working_directory, additional_workspace_directories_json, \
                     subagent_spec_json FROM sessions WHERE id = ?1",
                    [id],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .expect("the row")
        };
        for (id, _, expected) in &specs {
            let (directory, roots, spec) = stored(&connection, id);
            assert_eq!(directory, "/w", "the data moves with the column");
            assert_eq!(roots, "[\"/w/x\"]");
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&spec).expect("json"),
                *expected,
                "spec {id}"
            );
        }

        let before: Vec<(String, String, String)> = specs
            .iter()
            .map(|(id, ..)| stored(&connection, id))
            .collect();
        let transaction = connection.transaction().expect("transaction");
        sessions_name_their_working_directory(&transaction).expect("a replay");
        subagent_specs_name_their_network(&transaction).expect("a replay");
        subagent_specs_name_their_allow_lists(&transaction).expect("a replay");
        transaction.commit().expect("commit");
        let after: Vec<(String, String, String)> = specs
            .iter()
            .map(|(id, ..)| stored(&connection, id))
            .collect();
        assert_eq!(after, before, "a replay is a no-op");
    }

    /// A format-9 archive, the one 0.70 through 0.75 wrote, takes 0.76's names for a session's
    /// directories and the three scope fields for its spec, with the session's own directory as
    /// the row's; a replay is a no-op, and the converted archive reads. A format-14 archive, the
    /// one 0.78 wrote, takes the allow-list keys its older specs lack and nothing else.
    #[test]
    fn a_format_9_archive_takes_the_working_directory_names() {
        let mut document = serde_json::json!({
            "format_version": 9,
            "meka_version": "0.75.0",
            "exported_at": "now",
            "root_session_id": "11111111-1111-4111-8111-111111111111",
            "blobs": [],
            "sessions": [{
                "id": "11111111-1111-4111-8111-111111111111",
                "parent_id": null,
                "created_at": "2020-01-01T00:00:00Z",
                "updated_at": "2020-01-01T00:00:00Z",
                "cwd": "/w",
                "permission": "read",
                "capabilities_json": null,
                "approvals": false,
                "additional_roots": ["/w/x"],
                "subagent_spec_json": "{\"permission\":\"read\",\"readable_roots\":[\"/r\"]}",
                "profile": "work",
                "stats": {
                    "turns": 0,
                    "input_tokens": 0,
                    "output_tokens": 0,
                    "cache_creation_input_tokens": 0,
                    "cache_read_input_tokens": 0,
                    "redactions": 0,
                    "redacted_images": 0,
                    "redacted_bytes": 0,
                    "turn_position": {"prompt_index": 0, "turn_index": 0},
                },
                "turns": [],
                "events": [],
                "scratchpad_entries": {},
            }],
        });
        let current = u64::from(crate::store::export::SESSION_EXPORT_FORMAT_VERSION);
        assert!(bring_archive_forward(&mut document, current));
        let session = &document["sessions"][0];
        assert_eq!(session["working_directory"], "/w");
        assert_eq!(
            session["additional_workspace_directories"],
            serde_json::json!(["/w/x"])
        );
        assert!(session.get("cwd").is_none() && session.get("additional_roots").is_none());
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(
                session["subagent_spec_json"].as_str().expect("spec")
            )
            .expect("json"),
            serde_json::json!({
                "permission": "read",
                "working_directory": "/w",
                "additional_readable_directories": ["/r"],
                "network": "host",
                "allowed_servers": null,
                "allowed_tools": null,
            })
        );
        let once = document.clone();
        document["format_version"] = 9.into();
        assert!(bring_archive_forward(&mut document, current));
        assert_eq!(document, once, "a replay is a no-op");
        let export = crate::store::export::parse_session_export(once.to_string().as_bytes())
            .expect("a converted archive reads");
        assert_eq!(
            export.sessions[0].working_directory.as_deref(),
            Some(std::path::Path::new("/w"))
        );

        // 0.78 wrote format 14 with the names above, and a spec of a worker from before 0.76
        // without the allow-list keys, which nothing had stamped by then; the door gives them.
        let mut later = once.clone();
        later["format_version"] = 14.into();
        later["sessions"][0]["subagent_spec_json"] = concat!(
            r#"{"permission":"read","working_directory":"/w","#,
            r#""additional_readable_directories":["/r"],"network":"host"}"#
        )
        .into();
        assert!(bring_archive_forward(&mut later, current));
        assert_eq!(
            later, once,
            "a 0.78 archive's spec takes the keys at the door"
        );
    }

    /// 0.76's last step types what Meka wrote into a user message on another's behalf: a `user`
    /// row that is an inbox item becomes a `user_blocks` row holding the item's block, with the
    /// source and the words the header carried and neither an id nor a class, which it never
    /// held; a `text` block that is a scheduled fire or a report takes its kind, the job's and the
    /// tasks' ids resolved against the session's own rows where they are there and kept short
    /// otherwise; a report written as the last section of a context block moves out behind it; a
    /// person's words are left alone; and a replay changes nothing.
    #[tokio::test]
    async fn inbox_items_fires_and_reports_are_blocks_types_what_meka_relayed() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("meka.db");
        let report = "[Background task reporting at 2026-10-15 14:33 +00:00]\nYou started these \
                      earlier and did not wait for them.\n\n---\n\n**e099fc5f** (sleep 6) \
                      finished after 6s.\n\nBUILD-OK\n";
        let context_with_report = format!(
            "<context>\n[Permission context]\nLevel: read.\n\n[Skills]\nnone\n\n{report}</context>"
        );
        let fire = "[Scheduled job 1a2b3c4d fired 2026-10-15 14:02 +00:00]\n\ncheck the \
                    news\n\n[Gate output]\nnew items";
        {
            let mut connection = rusqlite::Connection::open(&path).expect("open");
            connection
                .execute_batch(BASELINE_0_42)
                .expect("the baseline builds");
            stopped_before(&mut connection, "inbox_items_fires_and_reports_are_blocks");
            plant_session(&connection, "s");
            connection
                .execute(
                    "INSERT INTO background_tasks (id, session_id, tool, label, status, \
                     started_at) VALUES ('e099fc5f-0000-4000-8000-000000000000', 's', \
                     'shell_execute', 'sleep 6', 'completed', 'now')",
                    [],
                )
                .expect("a task row");
            connection
                .execute(
                    "INSERT INTO scheduled_jobs (id, session_id, kind, spec, prompt, created_at, \
                     next_fire_at) VALUES ('1a2b3c4d-0000-4000-8000-000000000000', 's', 'at', \
                     '2026-10-15T14:02:00Z', 'check the news', 'now', 'now')",
                    [],
                )
                .expect("a job row");
            plant_message_of_kind(
                &connection,
                "s",
                "user",
                "[Message from telegram, arrived 2026-10-15 14:00 +00:00]\nhello there",
            );
            plant_message_of_kind(
                &connection,
                "s",
                "user_blocks",
                &serde_json::json!([
                    { "type": "turn_context", "text": context_with_report },
                    { "type": "text", "text": "typed words" },
                ])
                .to_string(),
            );
            plant_message_of_kind(
                &connection,
                "s",
                "tool_results",
                &serde_json::json!([
                    { "type": "tool_result", "tool_use_id": "t", "content": [], "is_error": false },
                    { "type": "text", "text": report },
                    { "type": "text", "text": "[Message arrived 2026-10-15 14:01 +00:00 while you were working]\nstop" },
                ])
                .to_string(),
            );
            plant_message_of_kind(
                &connection,
                "s",
                "user_blocks",
                &serde_json::json!([
                    { "type": "turn_context", "text": "<context>\n[Permission context]\n</context>" },
                    { "type": "text", "text": fire },
                ])
                .to_string(),
            );
            plant_message_of_kind(&connection, "s", "user", "plain words");
        }

        crate::store::Store::open(
            Some(&path),
            &Context::default(),
            crate::clock::Clock::system(),
        )
        .await
        .expect("the store migrates on open");

        let mut connection = rusqlite::Connection::open(&path).expect("reopen");
        let rows = |connection: &rusqlite::Connection| -> Vec<(String, serde_json::Value)> {
            let mut statement = connection
                .prepare("SELECT kind, content FROM messages ORDER BY id")
                .expect("prepare");
            statement
                .query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })
                .expect("query")
                .map(|row| {
                    let (kind, content) = row.expect("row");
                    let content = serde_json::from_str(&content)
                        .unwrap_or(serde_json::Value::String(content));
                    (kind, content)
                })
                .collect()
        };
        let converted = rows(&connection);
        assert_eq!(converted[0].0, "user_blocks");
        assert_eq!(
            converted[0].1,
            serde_json::json!([{
                "type": "inbox",
                "source": "telegram",
                "body": "hello there",
                "text": "[Message from telegram, arrived 2026-10-15 14:00 +00:00]\nhello there",
            }])
        );
        assert_eq!(
            converted[1].1,
            serde_json::json!([
                { "type": "turn_context", "text": "<context>\n[Permission context]\nLevel: read.\n\n[Skills]\nnone\n</context>" },
                { "type": "background_report", "task_ids": ["e099fc5f-0000-4000-8000-000000000000"], "text": report },
                { "type": "text", "text": "typed words" },
            ]),
            "the report moves out of the context block, behind it"
        );
        assert_eq!(converted[2].0, "tool_results");
        assert_eq!(
            converted[2].1[1],
            serde_json::json!({ "type": "background_report", "task_ids": ["e099fc5f-0000-4000-8000-000000000000"], "text": report })
        );
        assert_eq!(
            converted[2].1[2],
            serde_json::json!({
                "type": "inbox",
                "body": "stop",
                "text": "[Message arrived 2026-10-15 14:01 +00:00 while you were working]\nstop",
            })
        );
        assert_eq!(
            converted[3].1[1],
            serde_json::json!({
                "type": "scheduled",
                "schedule_id": "1a2b3c4d-0000-4000-8000-000000000000",
                "prompt": "check the news",
                "text": fire,
            })
        );
        assert_eq!(
            converted[4],
            (
                "user_blocks".to_string(),
                serde_json::json!([{"type": "text", "text": "plain words"}])
            ),
            "a person's words are left alone, as the one text block every one is written as"
        );

        let transaction = connection.transaction().expect("transaction");
        inbox_items_fires_and_reports_are_blocks(&transaction).expect("a replay");
        transaction.commit().expect("commit");
        assert_eq!(rows(&connection), converted, "a replay is a no-op");
    }

    /// A format-10 archive, the one 0.76's development builds wrote, takes the blocks 0.76 gives
    /// what Meka relayed, with a task or a job named by the short id the text carried, since an
    /// archive has no rows to resolve it against; a replay is a no-op, and the converted archive
    /// reads.
    #[test]
    fn a_format_10_archive_takes_the_relayed_blocks() {
        let mut document = serde_json::json!({
            "format_version": 10,
            "meka_version": "0.76.0",
            "exported_at": "now",
            "root_session_id": "11111111-1111-4111-8111-111111111111",
            "blobs": [],
            "sessions": [{
                "id": "11111111-1111-4111-8111-111111111111",
                "parent_id": null,
                "created_at": "2020-01-01T00:00:00Z",
                "updated_at": "2020-01-01T00:00:00Z",
                "working_directory": "/w",
                "permission": "read",
                "capabilities_json": null,
                "approvals": false,
                "additional_workspace_directories": [],
                "subagent_spec_json": null,
                "profile": "work",
                "stats": {
                    "turns": 0,
                    "input_tokens": 0,
                    "output_tokens": 0,
                    "cache_creation_input_tokens": 0,
                    "cache_read_input_tokens": 0,
                    "redactions": 0,
                    "redacted_images": 0,
                    "redacted_bytes": 0,
                    "turn_position": {"prompt_index": 0, "turn_index": 0},
                },
                "turns": [],
                "events": [{
                    "at": "2020-01-01T00:00:00Z",
                    "turn_id": null,
                    "event": {"Append": {"role": "user", "content": [
                        {"type": "turn_context", "text": "<context>\n[Permission context]\n\n[Background task reporting at now]\n**7f3a1c22** (make) finished after 6s.\n\nok\n</context>"},
                        {"type": "text", "text": "[Message from a client, arrived now]\nhello"},
                    ]}},
                }],
                "scratchpad_entries": {},
            }],
        });
        let current = u64::from(crate::store::export::SESSION_EXPORT_FORMAT_VERSION);
        assert!(bring_archive_forward(&mut document, current));
        let content = &document["sessions"][0]["events"][0]["event"]["Append"]["content"];
        assert_eq!(
            *content,
            serde_json::json!([
                {"type": "turn_context", "text": "<context>\n[Permission context]\n</context>"},
                {"type": "background_report", "task_ids": ["7f3a1c22"], "text": "[Background task reporting at now]\n**7f3a1c22** (make) finished after 6s.\n\nok\n"},
                {"type": "inbox", "source": "a client", "body": "hello", "text": "[Message from a client, arrived now]\nhello"},
            ])
        );
        let once = document.clone();
        document["format_version"] = 10.into();
        assert!(bring_archive_forward(&mut document, current));
        assert_eq!(document, once, "a replay is a no-op");
        let export = crate::store::export::parse_session_export(once.to_string().as_bytes())
            .expect("a converted archive reads");
        assert!(matches!(
            &export.sessions[0].events[0].event,
            crate::conversation::Event::Append(message)
                if matches!(message.content[1], crate::conversation::ContentBlock::BackgroundReport { .. })
        ));
    }

    /// A `repair` row's replacement messages take the blocks the rows they replaced took: an
    /// inbox item typed, a report moved out of the context block; the assistant's message and a
    /// repair holding nothing are left alone, and a replay changes nothing.
    #[tokio::test]
    async fn repairs_take_the_relayed_blocks_types_the_replacement_messages() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("meka.db");
        let repair = serde_json::json!({"Repair": {"replaced_count": 2, "messages": [
            {"role": "user", "content": [
                {"type": "turn_context", "text": "<context>\n[Permission context]\n\n[Background task reporting at now]\n**7f3a1c22** (make) finished after 6s.\n\nok\n</context>"},
                {"type": "text", "text": "[Message from a client, arrived now]\nhello"},
            ]},
            {"role": "assistant", "content": [
                {"type": "text", "text": "[Message from me, arrived now]\nnot a user message"},
            ]},
        ]}});
        let empty = r#"{"Repair":{"replaced_count":1,"messages":[]}}"#;
        {
            let mut connection = rusqlite::Connection::open(&path).expect("open");
            connection
                .execute_batch(BASELINE_0_42)
                .expect("the baseline builds");
            stopped_before(&mut connection, "repairs_take_the_relayed_blocks");
            plant_session(&connection, "s");
            plant_message_of_kind(&connection, "s", "repair", &repair.to_string());
            plant_message_of_kind(&connection, "s", "repair", empty);
        }

        crate::store::Store::open(
            Some(&path),
            &Context::default(),
            crate::clock::Clock::system(),
        )
        .await
        .expect("the store migrates on open");

        let mut connection = rusqlite::Connection::open(&path).expect("reopen");
        let converted = stored_messages(&connection);
        let event: serde_json::Value = serde_json::from_str(&converted[0].1).expect("json");
        assert_eq!(
            event["Repair"]["messages"][0]["content"],
            serde_json::json!([
                {"type": "turn_context", "text": "<context>\n[Permission context]\n</context>"},
                {"type": "background_report", "task_ids": ["7f3a1c22"], "text": "[Background task reporting at now]\n**7f3a1c22** (make) finished after 6s.\n\nok\n"},
                {"type": "inbox", "source": "a client", "body": "hello", "text": "[Message from a client, arrived now]\nhello"},
            ])
        );
        assert_eq!(
            event["Repair"]["messages"][1], repair["Repair"]["messages"][1],
            "the assistant's message is left alone"
        );
        assert_eq!(converted[1].1, empty);

        let transaction = connection.transaction().expect("transaction");
        repairs_take_the_relayed_blocks(&transaction).expect("a replay");
        transaction.commit().expect("commit");
        assert_eq!(
            stored_messages(&connection),
            converted,
            "a replay is a no-op"
        );
    }

    /// A report block names the tasks its id lines name and nothing else: an id the block holds
    /// for a line is kept in full though the row is gone, one it holds none for resolves to the
    /// session's row where there is one and stays short otherwise, a bold line of a task's own
    /// output names no task, a report in a repair's messages is read the same, a block already
    /// right is left alone, and a replay changes nothing.
    #[tokio::test]
    async fn background_reports_name_only_their_tasks_reads_the_id_lines() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("meka.db");
        let report = "[Background tasks (2) reporting at now]\nYou started these.\n\n---\n\n\
                      **2a843993** (web_search) finished after 9s.\n\n**Sources:**\n- one\n\n\
                      ---\n\n**deadbeef** (make) failed after 1s.\n\n**Top news (today):**\n\
                      **Summary** (one line):\n**cafebabe**: a commit\n";
        let named = serde_json::json!(["2a843993-0000-4000-8000-000000000000", "deadbeef"]);
        let swept = "deadbeef-0000-4000-8000-000000000000";
        let right = serde_json::json!([
            {"type": "turn_context", "text": "<context/>"},
            {"type": "background_report", "task_ids": named, "text": report},
        ])
        .to_string();
        {
            let mut connection = rusqlite::Connection::open(&path).expect("open");
            connection
                .execute_batch(BASELINE_0_42)
                .expect("the baseline builds");
            stopped_before(&mut connection, "background_reports_name_only_their_tasks");
            plant_session(&connection, "s");
            connection
                .execute(
                    "INSERT INTO background_tasks (id, session_id, tool, label, status, \
                     started_at) VALUES ('2a843993-0000-4000-8000-000000000000', 's', \
                     'web_search', 'news', 'completed', 'now')",
                    [],
                )
                .expect("a task row");
            plant_message_of_kind(
                &connection,
                "s",
                "tool_results",
                &serde_json::json!([
                    {"type": "tool_result", "tool_use_id": "t", "content": [], "is_error": false},
                    {"type": "background_report", "task_ids": ["2a843993-0000-4000-8000-000000000000", "Sources:", swept, "Top news (today):"], "text": report},
                ])
                .to_string(),
            );
            plant_message_of_kind(&connection, "s", "user_blocks", &right);
            plant_message_of_kind(
                &connection,
                "s",
                "repair",
                &serde_json::json!({"Repair": {"replaced_count": 1, "messages": [
                    {"role": "user", "content": [
                        {"type": "background_report", "task_ids": ["Sources:"], "text": report},
                    ]},
                ]}})
                .to_string(),
            );
        }

        crate::store::Store::open(
            Some(&path),
            &Context::default(),
            crate::clock::Clock::system(),
        )
        .await
        .expect("the store migrates on open");

        let mut connection = rusqlite::Connection::open(&path).expect("reopen");
        let converted = stored_messages(&connection);
        let results: serde_json::Value = serde_json::from_str(&converted[0].1).expect("json");
        assert_eq!(
            results[1]["task_ids"],
            serde_json::json!(["2a843993-0000-4000-8000-000000000000", swept]),
            "the swept task keeps the full id the block held: {results}"
        );
        assert_eq!(converted[1].1, right, "a block already right is left alone");
        let repair: serde_json::Value = serde_json::from_str(&converted[2].1).expect("json");
        assert_eq!(
            repair["Repair"]["messages"][0]["content"][0]["task_ids"], named,
            "{repair}"
        );

        let transaction = connection.transaction().expect("transaction");
        background_reports_name_only_their_tasks(&transaction).expect("a replay");
        transaction.commit().expect("commit");
        assert_eq!(
            stored_messages(&connection),
            converted,
            "a replay is a no-op"
        );
    }

    /// A format-10 archive's `Repair` events take the blocks its `Append`s take, and a report in
    /// either names only the tasks its id lines name; a replay is a no-op, and the converted
    /// archive reads.
    #[test]
    fn a_format_10_archive_types_its_repairs_and_names_only_the_tasks() {
        let mut document = serde_json::json!({
            "format_version": 10,
            "meka_version": "0.76.0",
            "exported_at": "now",
            "root_session_id": "11111111-1111-4111-8111-111111111111",
            "blobs": [],
            "sessions": [{
                "id": "11111111-1111-4111-8111-111111111111",
                "parent_id": null,
                "created_at": "2020-01-01T00:00:00Z",
                "updated_at": "2020-01-01T00:00:00Z",
                "working_directory": "/w",
                "permission": "read",
                "capabilities_json": null,
                "approvals": false,
                "additional_workspace_directories": [],
                "subagent_spec_json": null,
                "profile": "work",
                "stats": {
                    "turns": 0,
                    "input_tokens": 0,
                    "output_tokens": 0,
                    "cache_creation_input_tokens": 0,
                    "cache_read_input_tokens": 0,
                    "redactions": 0,
                    "redacted_images": 0,
                    "redacted_bytes": 0,
                    "turn_position": {"prompt_index": 0, "turn_index": 0},
                },
                "turns": [],
                "events": [{
                    "at": "2020-01-01T00:00:00Z",
                    "turn_id": null,
                    "event": {"Repair": {"replaced_count": 1, "messages": [
                        {"role": "user", "content": [
                            {"type": "turn_context", "text": "<context>\n[Permission context]\n</context>"},
                            {"type": "text", "text": "[Background task reporting at now]\n**7f3a1c22** (make) finished after 6s.\n\n**Sources:**\n- one\n**Summary** (one line):\n**cafebabe**: a commit\n"},
                        ]},
                    ]}},
                }],
                "scratchpad_entries": {},
            }],
        });
        let current = u64::from(crate::store::export::SESSION_EXPORT_FORMAT_VERSION);
        assert!(bring_archive_forward(&mut document, current));
        let content =
            &document["sessions"][0]["events"][0]["event"]["Repair"]["messages"][0]["content"];
        assert_eq!(
            *content,
            serde_json::json!([
                {"type": "turn_context", "text": "<context>\n[Permission context]\n</context>"},
                {"type": "background_report", "task_ids": ["7f3a1c22"], "text": "[Background task reporting at now]\n**7f3a1c22** (make) finished after 6s.\n\n**Sources:**\n- one\n**Summary** (one line):\n**cafebabe**: a commit\n"},
            ])
        );
        let once = document.clone();
        document["format_version"] = 10.into();
        assert!(bring_archive_forward(&mut document, current));
        assert_eq!(document, once, "a replay is a no-op");
        let export = crate::store::export::parse_session_export(once.to_string().as_bytes())
            .expect("a converted archive reads");
        assert!(matches!(
            &export.sessions[0].events[0].event,
            crate::conversation::Event::Repair { messages, .. }
                if matches!(messages[0].content[1], crate::conversation::ContentBlock::BackgroundReport { .. })
        ));
    }

    /// A 0.76 archive whose events hold no shape older than the current one takes the version
    /// stamp and the link 0.87 gives every event, none for an event that copies nothing, and no
    /// more.
    #[test]
    fn a_format_11_archive_takes_only_its_stamp_and_its_links() {
        let mut document = serde_json::json!({
            "format_version": 11,
            "meka_version": "0.76.0",
            "exported_at": "now",
            "root_session_id": "11111111-1111-4111-8111-111111111111",
            "blobs": [],
            "sessions": [{
                "id": "11111111-1111-4111-8111-111111111111",
                "parent_id": null,
                "created_at": "2020-01-01T00:00:00Z",
                "updated_at": "2020-01-01T00:00:00Z",
                "working_directory": "/w",
                "permission": "read",
                "capabilities_json": null,
                "approvals": false,
                "additional_workspace_directories": [],
                "subagent_spec_json": null,
                "profile": "work",
                "stats": {
                    "turns": 0,
                    "input_tokens": 0,
                    "output_tokens": 0,
                    "cache_creation_input_tokens": 0,
                    "cache_read_input_tokens": 0,
                    "redactions": 0,
                    "redacted_images": 0,
                    "redacted_bytes": 0,
                    "turn_position": {"prompt_index": 0, "turn_index": 0},
                },
                "turns": [],
                "events": [{
                    "at": "2020-01-01T00:00:00Z",
                    "turn_id": null,
                    "event": {"Append": {"role": "assistant", "content": [
                        {"type": "thinking", "thinking": "hmm", "opaque": {"type": "signed", "signature": "MAC"}},
                        {"type": "text", "text": "answer"},
                    ]}},
                }],
                "scratchpad_entries": {},
            }],
        });
        let current = u64::from(crate::store::export::SESSION_EXPORT_FORMAT_VERSION);
        let mut before = document.clone();
        before["format_version"] = current.into();
        // An event copies none, which an archive before 0.87 does not say, 0.92 records the
        // thinking's text as the part it was, and the session names no tool it called.
        before["sessions"][0]["events"][0]["copy_of"] = serde_json::Value::Null;
        before["sessions"][0]["stats"]["tools_used"] = serde_json::json!([]);
        before["sessions"][0]["events"][0]["event"]["Append"]["content"][0] = serde_json::json!(
            {"type": "thinking", "opaque": {"type": "signed", "signature": "MAC"},
             "parts": [{"kind": "reasoning", "text": "hmm"}]}
        );
        assert!(bring_archive_forward(&mut document, current));
        assert_eq!(
            document, before,
            "nothing else to convert but the version stamp"
        );
        let export = crate::store::export::parse_session_export(document.to_string().as_bytes())
            .expect("a 0.76 archive reads");
        assert!(matches!(
            &export.sessions[0].events[0].event,
            crate::conversation::Event::Append(message)
                if matches!(&message.content[0], crate::conversation::ContentBlock::Thinking {
                    opaque: Some(crate::conversation::OpaqueReasoning::Signed { .. }), ..
                })
        ));
    }

    /// A 0.77 archive's turns carry every column but the cancel reason, which is optional on the
    /// row too, and the level, which a turn no opening names one for takes from its session: a
    /// canceled turn comes back canceled by nobody in particular.
    #[test]
    fn a_format_12_archive_s_turns_take_only_a_level() {
        let mut document = serde_json::json!({
            "format_version": 12,
            "meka_version": "0.77.0",
            "exported_at": "now",
            "root_session_id": "11111111-1111-4111-8111-111111111111",
            "blobs": [],
            "sessions": [{
                "id": "11111111-1111-4111-8111-111111111111",
                "parent_id": null,
                "created_at": "2020-01-01T00:00:00Z",
                "updated_at": "2020-01-01T00:00:00Z",
                "working_directory": "/w",
                "permission": "read",
                "capabilities_json": null,
                "approvals": false,
                "additional_workspace_directories": [],
                "subagent_spec_json": null,
                "profile": "work",
                "stats": {
                    "turns": 1,
                    "input_tokens": 0,
                    "output_tokens": 0,
                    "cache_creation_input_tokens": 0,
                    "cache_read_input_tokens": 0,
                    "redactions": 0,
                    "redacted_images": 0,
                    "redacted_bytes": 0,
                    "turn_position": {"prompt_index": 1, "turn_index": 1},
                },
                "turns": [{
                    "id": "22222222-2222-4222-8222-222222222222",
                    "source": "client",
                    "started_at": "2020-01-01T00:00:00Z",
                    "ended_at": "2020-01-01T00:00:01Z",
                    "status": "canceled",
                    "stop_reason": null,
                    "error_type": null,
                    "detail": null,
                    "usage": {
                        "input_tokens": 0,
                        "output_tokens": 0,
                        "cache_creation_input_tokens": 0,
                        "cache_read_input_tokens": 0,
                    },
                }],
                "events": [],
                "scratchpad_entries": {},
            }],
        });
        let current = u64::from(crate::store::export::SESSION_EXPORT_FORMAT_VERSION);
        let mut before = document.clone();
        before["format_version"] = current.into();
        // With no opening message to read a level from, the turn takes its session's, and the
        // session names no tool it called.
        before["sessions"][0]["turns"][0]["permission"] = "read".into();
        before["sessions"][0]["stats"]["tools_used"] = serde_json::json!([]);
        assert!(bring_archive_forward(&mut document, current));
        assert_eq!(
            document, before,
            "nothing to convert but the version stamp, the turn's level and the tools"
        );
        let export = crate::store::export::parse_session_export(document.to_string().as_bytes())
            .expect("a 0.77 archive reads");
        let turn = &export.sessions[0].turns[0];
        assert_eq!(turn.status.as_deref(), Some("canceled"));
        assert_eq!(turn.cancel_reason, None);
    }

    /// A format 13 archive's turns carry every column but the serving profile, which is optional
    /// on the row too, and the level, which a turn no opening names one for takes from its
    /// session: every turn reads as the session's own profile's.
    #[test]
    fn a_format_13_archive_s_turns_take_only_a_level() {
        let mut document = serde_json::json!({
            "format_version": 13,
            "meka_version": "0.78.0-dev",
            "exported_at": "now",
            "root_session_id": "11111111-1111-4111-8111-111111111111",
            "blobs": [],
            "sessions": [{
                "id": "11111111-1111-4111-8111-111111111111",
                "parent_id": null,
                "created_at": "2020-01-01T00:00:00Z",
                "updated_at": "2020-01-01T00:00:00Z",
                "working_directory": "/w",
                "permission": "read",
                "capabilities_json": null,
                "approvals": false,
                "additional_workspace_directories": [],
                "subagent_spec_json": null,
                "profile": "work",
                "stats": {
                    "turns": 1,
                    "input_tokens": 0,
                    "output_tokens": 0,
                    "cache_creation_input_tokens": 0,
                    "cache_read_input_tokens": 0,
                    "redactions": 0,
                    "redacted_images": 0,
                    "redacted_bytes": 0,
                    "turn_position": {"prompt_index": 1, "turn_index": 1},
                },
                "turns": [{
                    "id": "22222222-2222-4222-8222-222222222222",
                    "source": "client",
                    "started_at": "2020-01-01T00:00:00Z",
                    "ended_at": "2020-01-01T00:00:01Z",
                    "status": "succeeded",
                    "stop_reason": "end_turn",
                    "error_type": null,
                    "detail": null,
                    "cancel_reason": null,
                    "usage": {
                        "input_tokens": 0,
                        "output_tokens": 0,
                        "cache_creation_input_tokens": 0,
                        "cache_read_input_tokens": 0,
                    },
                }],
                "events": [],
                "scratchpad_entries": {},
            }],
        });
        let current = u64::from(crate::store::export::SESSION_EXPORT_FORMAT_VERSION);
        let mut before = document.clone();
        before["format_version"] = current.into();
        // With no opening message to read a level from, the turn takes its session's, and the
        // session names no tool it called.
        before["sessions"][0]["turns"][0]["permission"] = "read".into();
        before["sessions"][0]["stats"]["tools_used"] = serde_json::json!([]);
        assert!(bring_archive_forward(&mut document, current));
        assert_eq!(
            document, before,
            "nothing to convert but the version stamp, the turn's level and the tools"
        );
        let export = crate::store::export::parse_session_export(document.to_string().as_bytes())
            .expect("a format 13 archive reads");
        let turn = &export.sessions[0].turns[0];
        assert_eq!(turn.status.as_deref(), Some("succeeded"));
        assert_eq!(turn.profile, None);
    }

    /// A boundary from before 0.84 decodes with the commonest record, the row is rewritten once
    /// in the shape a 0.84 write produces, a boundary already carrying a record keeps it, and a
    /// replay rewrites nothing.
    ///
    /// Through `Store::open` and `load_events`, because the record is required at decode: a row
    /// without it would be dropped with a warning and the resume would lose the summary.
    #[tokio::test]
    async fn a_boundary_from_before_0_84_takes_the_commonest_record() {
        use crate::conversation::{CompactionSource, CompactionTrigger, Event};

        let directory = tempfile::tempdir().expect("a directory for the store");
        let path = directory.path().join("meka.db");
        let session = uuid::Uuid::new_v4().to_string();
        let bare = r#"{"CompactBoundary":{"summary":{"role":"user","content":[{"type":"text","text":"s"}]},"replaced_count":2,"loaded_tools_snapshot":[],"checklist_snapshot":{"next_id":1,"items":[]}}}"#;
        let recorded = r#"{"CompactBoundary":{"summary":{"role":"user","content":[{"type":"text","text":"s"}]},"replaced_count":3,"loaded_tools_snapshot":[],"checklist_snapshot":{"next_id":1,"items":[]},"trigger":"manual","source":"summarizer","memories_written":["notes"],"kept_recent":false}}"#;
        {
            let mut connection = rusqlite::Connection::open(&path).expect("open");
            connection
                .execute_batch(BASELINE_0_42)
                .expect("the baseline builds");
            stopped_before(
                &mut connection,
                "compact_boundaries_record_their_compaction",
            );
            plant_session(&connection, &session);
            plant_message_of_kind(&connection, &session, "compact_boundary", bare);
            plant_message_of_kind(&connection, &session, "compact_boundary", recorded);
        }

        let store = crate::store::Store::open(
            Some(&path),
            &Context::default(),
            crate::clock::Clock::system(),
        )
        .await
        .expect("the store migrates on open");
        let events = store
            .load_events(session.parse().expect("a uuid"))
            .await
            .expect("load");
        let records: Vec<_> = events
            .iter()
            .map(|event| match event {
                Event::CompactBoundary { record, .. } => record.clone(),
                other => panic!("every row is a boundary: {other:?}"),
            })
            .collect();
        assert_eq!(records.len(), 2, "{events:?}");
        assert_eq!(records[0].trigger, CompactionTrigger::Reactive);
        assert_eq!(records[0].source, CompactionSource::Checkpoint);
        assert!(records[0].memories_written.is_empty());
        assert!(records[0].kept_recent);
        assert_eq!(records[1].trigger, CompactionTrigger::Manual);
        assert_eq!(records[1].source, CompactionSource::Summarizer);
        assert_eq!(records[1].memories_written, vec!["notes".to_string()]);
        assert!(!records[1].kept_recent);

        let mut connection = rusqlite::Connection::open(&path).expect("reopen");
        let after = stored_messages(&connection);
        assert_eq!(
            after[1].1,
            recorded.replace(
                r#""kept_recent":false}}"#,
                r#""kept_recent":false,"checkpoint":[],"written_summary":""}}"#
            ),
            "a row carrying its record keeps it, and takes only what 0.88 records beside it"
        );
        assert_eq!(
            after[0].1,
            serde_json::to_string(&events[0]).expect("encodes"),
            "the rewritten row is byte for byte what a 0.84 write produces"
        );
        let transaction = connection.transaction().expect("transaction");
        compact_boundaries_record_their_compaction(&transaction).expect("replay");
        transaction.commit().expect("commit");
        assert_eq!(
            stored_messages(&connection),
            after,
            "a replay finds nothing left in the old shape"
        );
    }

    /// A boundary from before 0.88 takes an empty checkpoint, since it recorded no rounds, a
    /// boundary that recorded its rounds keeps them, and a replay rewrites nothing. Through
    /// `Store::open` and `load_events`, because the checkpoint is required at decode.
    #[tokio::test]
    async fn a_boundary_from_before_0_88_records_an_empty_checkpoint() {
        use crate::conversation::Event;

        let directory = tempfile::tempdir().expect("a directory for the store");
        let path = directory.path().join("meka.db");
        let session = uuid::Uuid::new_v4().to_string();
        let bare = r#"{"CompactBoundary":{"summary":{"role":"user","content":[{"type":"text","text":"s"}]},"replaced_count":2,"loaded_tools_snapshot":[],"checklist_snapshot":{"next_id":1,"items":[]},"trigger":"manual","source":"checkpoint","memories_written":["notes"],"kept_recent":true}}"#;
        let recorded = r#"{"CompactBoundary":{"summary":{"role":"user","content":[{"type":"text","text":"s"}]},"replaced_count":2,"loaded_tools_snapshot":[],"checklist_snapshot":{"next_id":1,"items":[]},"trigger":"manual","source":"checkpoint","memories_written":[],"kept_recent":true,"checkpoint":[{"role":"assistant","content":[{"type":"text","text":"saving"}]}]}}"#;
        {
            let mut connection = rusqlite::Connection::open(&path).expect("open");
            connection
                .execute_batch(BASELINE_0_42)
                .expect("the baseline builds");
            stopped_before(
                &mut connection,
                "compact_boundaries_record_an_empty_checkpoint",
            );
            plant_session(&connection, &session);
            plant_message_of_kind(&connection, &session, "compact_boundary", bare);
            plant_message_of_kind(&connection, &session, "compact_boundary", recorded);
        }

        let store = crate::store::Store::open(
            Some(&path),
            &Context::default(),
            crate::clock::Clock::system(),
        )
        .await
        .expect("the store migrates on open");
        let events = store
            .load_events(session.parse().expect("a uuid"))
            .await
            .expect("load");
        let rounds: Vec<usize> = events
            .iter()
            .map(|event| match event {
                Event::CompactBoundary { record, .. } => record.checkpoint.len(),
                other => panic!("every row is a boundary: {other:?}"),
            })
            .collect();
        assert_eq!(rounds, vec![0, 1], "{events:?}");

        let mut connection = rusqlite::Connection::open(&path).expect("reopen");
        let after = stored_messages(&connection);
        let checkpoint = |content: &str| {
            serde_json::from_str::<serde_json::Value>(content).expect("json")["CompactBoundary"]
                ["checkpoint"]
                .clone()
        };
        assert_eq!(
            checkpoint(&after[1].1),
            checkpoint(recorded),
            "a recorded checkpoint is untouched"
        );
        assert_eq!(
            after[0].1,
            serde_json::to_string(&events[0]).expect("encodes"),
            "the rewritten row is byte for byte what a 0.88 write produces"
        );
        let transaction = connection.transaction().expect("transaction");
        compact_boundaries_record_an_empty_checkpoint(&transaction).expect("replay");
        transaction.commit().expect("commit");
        assert_eq!(
            stored_messages(&connection),
            after,
            "a replay finds nothing left in the old shape"
        );
    }

    /// A turn from before 0.88 records the level its opening message told the model; one whose
    /// opening told none takes its session's level, and one on a session at a level Meka does not
    /// know takes `read`. A turn that recorded its level keeps it, and a replay changes nothing.
    /// Through `Store::open` and `load_turns`, because the level is required at read.
    #[tokio::test]
    async fn a_turn_from_before_0_88_records_the_level_its_opening_told_the_model() {
        let directory = tempfile::tempdir().expect("a directory for the store");
        let path = directory.path().join("meka.db");
        let sessions = [
            ("told", "workspace", Some("unrestricted")),
            ("quiet", "workspace", None),
            ("unknown", "elevated", None),
        ]
        .map(|(name, level, told)| (name, uuid::Uuid::new_v4().to_string(), level, told));
        let turns: Vec<String> = sessions
            .iter()
            .map(|_| uuid::Uuid::new_v4().to_string())
            .collect();
        {
            let mut connection = rusqlite::Connection::open(&path).expect("open");
            connection
                .execute_batch(BASELINE_0_42)
                .expect("the baseline builds");
            stopped_before(&mut connection, "turns_record_their_permission_level");
            for ((_, session, level, told), turn) in sessions.iter().zip(&turns) {
                plant_session(&connection, session);
                connection
                    .execute(
                        "UPDATE sessions SET permission = ?1 WHERE id = ?2",
                        rusqlite::params![level, session],
                    )
                    .expect("the session's level");
                connection
                    .execute(
                        "INSERT INTO turns (id, session_id, source, started_at) \
                         VALUES (?1, ?2, 'client', 'now')",
                        rusqlite::params![turn, session],
                    )
                    .expect("a turn");
                let opening = match told {
                    Some(level) => serde_json::json!([
                        {"type": "turn_context", "text": format!(
                            "<context>\n[Permission context]\nLevel: {level}. Approvals: off.\n"
                        )},
                        {"type": "text", "text": "hi"},
                    ]),
                    None => serde_json::json!([{"type": "text", "text": "hi"}]),
                };
                connection
                    .execute(
                        "INSERT INTO messages (session_id, kind, content, created_at, turn_id) \
                         VALUES (?1, 'user_blocks', ?2, 'now', ?3)",
                        rusqlite::params![session, opening.to_string(), turn],
                    )
                    .expect("the turn's opening");
                // A later message naming another level, the turn's own or one of no turn, is not
                // the turn's opening.
                let later = serde_json::json!([{"type": "turn_context", "text":
                    "<context>\n[Permission context]\nLevel: none. Approvals: off.\n"}]);
                connection
                    .execute(
                        "INSERT INTO messages (session_id, kind, content, created_at, turn_id) \
                         VALUES (?1, 'user_blocks', ?2, 'now', ?3)",
                        rusqlite::params![session, later.to_string(), told.map(|_| turn.as_str())],
                    )
                    .expect("a later message");
            }
        }

        let store = crate::store::Store::open(
            Some(&path),
            &Context::default(),
            crate::clock::Clock::system(),
        )
        .await
        .expect("the store migrates on open");
        let mut levels = Vec::new();
        for (_, session, ..) in &sessions {
            let turns = store
                .turn_store()
                .load_turns(session.parse().expect("a uuid"))
                .await
                .expect("load");
            levels.extend(turns.into_iter().map(|turn| turn.permission));
        }
        use crate::permission::Permission;
        assert_eq!(levels, vec![
            Permission::Unrestricted,
            Permission::Workspace,
            Permission::Read
        ]);

        let mut connection = rusqlite::Connection::open(&path).expect("reopen");
        let stored = |connection: &rusqlite::Connection| -> Vec<(String, String)> {
            let mut statement = connection
                .prepare("SELECT id, permission FROM turns ORDER BY id")
                .expect("prepare");
            statement
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
                .expect("query")
                .collect::<rusqlite::Result<_>>()
                .expect("rows")
        };
        let after = stored(&connection);
        let transaction = connection.transaction().expect("transaction");
        transaction
            .execute("UPDATE sessions SET permission = 'none'", [])
            .expect("move every session's level");
        turns_record_their_permission_level(&transaction).expect("replay");
        transaction.commit().expect("commit");
        assert_eq!(
            stored(&connection),
            after,
            "a turn that records its level keeps it, whatever its session's is now"
        );
    }

    /// A turn's level is read from its own messages: the copies of older turns a compaction kept
    /// under it, ahead of its opening, are passed over, and so is a message of its own that names
    /// none, for the first of its own that does.
    #[test]
    fn a_turn_s_level_is_read_from_its_own_messages_past_the_copies_a_compaction_kept() {
        let mut connection = rusqlite::Connection::open_in_memory().expect("open");
        connection
            .execute_batch(BASELINE_0_42)
            .expect("the baseline builds");
        stopped_before(&mut connection, "turns_record_their_permission_level");
        let session = uuid::Uuid::new_v4().to_string();
        let (earlier, compacted) = (
            uuid::Uuid::new_v4().to_string(),
            uuid::Uuid::new_v4().to_string(),
        );
        plant_session(&connection, &session);
        for turn in [&earlier, &compacted] {
            connection
                .execute(
                    "INSERT INTO turns (id, session_id, source, started_at) \
                     VALUES (?1, ?2, 'client', 'now')",
                    rusqlite::params![turn, session],
                )
                .expect("a turn");
        }
        let context = |level: &str| {
            serde_json::json!([
                {"type": "turn_context", "text": format!(
                    "<context>\n[Permission context]\nLevel: {level}. Approvals: off.\n"
                )},
                {"type": "text", "text": "hi"},
            ])
            .to_string()
        };
        let insert = |turn: &str, content: String, copy_of: Option<i64>| {
            connection
                .execute(
                    "INSERT INTO messages (session_id, kind, content, created_at, turn_id, \
                     copy_of) VALUES (?1, 'user_blocks', ?2, 'now', ?3, ?4)",
                    rusqlite::params![session, content, turn, copy_of],
                )
                .expect("a message");
            connection.last_insert_rowid()
        };
        let original = insert(&earlier, context("none"), None);
        insert(&compacted, context("none"), Some(original));
        insert(
            &compacted,
            serde_json::json!([{"type": "image", "source": {"type": "blob", "hash": "h"}}])
                .to_string(),
            None,
        );
        insert(&compacted, context("workspace"), None);
        let transaction = connection.transaction().expect("transaction");
        turns_record_their_permission_level(&transaction).expect("the step runs");
        let level: String = transaction
            .query_row(
                "SELECT permission FROM turns WHERE id = ?1",
                [&compacted],
                |row| row.get(0),
            )
            .expect("the turn's level");
        assert_eq!(level, "workspace");
    }

    /// A session from before 0.92 names no tool it called, and a replay of the step finds the
    /// column it added.
    #[tokio::test]
    async fn a_session_from_before_0_92_names_no_tool_it_called() {
        let directory = tempfile::tempdir().expect("a directory for the store");
        let path = directory.path().join("meka.db");
        let session = uuid::Uuid::new_v4().to_string();
        {
            let mut connection = rusqlite::Connection::open(&path).expect("open");
            connection
                .execute_batch(BASELINE_0_42)
                .expect("the baseline builds");
            stopped_before(&mut connection, "sessions_record_the_tools_they_used");
            plant_session(&connection, &session);
        }

        let store = crate::store::Store::open(
            Some(&path),
            &Context::default(),
            crate::clock::Clock::system(),
        )
        .await
        .expect("the store migrates on open");
        let stats = store
            .load_session_stats(session.parse().expect("a uuid"))
            .await
            .expect("load");
        assert!(stats.tools_used.is_empty(), "{:?}", stats.tools_used);
        drop(store);

        let mut connection = rusqlite::Connection::open(&path).expect("reopen");
        let transaction = connection.transaction().expect("transaction");
        sessions_record_the_tools_they_used(&transaction).expect("a replay");
        transaction.commit().expect("commit");
    }

    /// A format 25 archive's counters name no tool, so each session takes none, and one that
    /// names some keeps them.
    #[test]
    fn a_format_25_archive_s_sessions_take_no_tools() {
        let tools = serde_json::json!([{"name": "file_read", "mcp": false}]);
        let mut archive = serde_json::json!({
            "format_version": ARCHIVE_FORMAT_0_92_DEVELOPMENT_2,
            "sessions": [
                {"stats": {"turns": 1}, "events": []},
                {"stats": {"turns": 1, "tools_used": tools.clone()}, "events": []},
            ],
        });
        assert!(bring_archive_forward(
            &mut archive,
            ARCHIVE_FORMAT_0_92_DEVELOPMENT_2 + 1
        ));
        assert_eq!(
            archive["sessions"][0]["stats"]["tools_used"],
            serde_json::json!([])
        );
        assert_eq!(archive["sessions"][1]["stats"]["tools_used"], tools);
    }

    /// A boundary from before 0.88 records the summary its message holds, up to the first section
    /// compaction writes after it; a message without the prefix records none, a boundary that
    /// records its summary keeps it, and a replay rewrites nothing. Through `Store::open` and
    /// `load_events`, because the summary is required at decode.
    #[tokio::test]
    async fn a_boundary_from_before_0_88_records_the_summary_its_message_holds() {
        use crate::conversation::Event;

        let directory = tempfile::tempdir().expect("a directory for the store");
        let path = directory.path().join("meka.db");
        let session = uuid::Uuid::new_v4().to_string();
        let boundary = |text: &str, written: Option<&str>| {
            let mut event = serde_json::json!({"CompactBoundary": {
                "summary": {"role": "user", "content": [{"type": "text", "text": text}]},
                "replaced_count": 2,
                "loaded_tools_snapshot": [],
                "checklist_snapshot": {"next_id": 1, "items": []},
                "trigger": "manual",
                "source": "checkpoint",
                "memories_written": [],
                "kept_recent": true,
                "checkpoint": [],
            }});
            if let Some(written) = written {
                event["CompactBoundary"]["written_summary"] = written.into();
            }
            event.to_string()
        };
        let composed = "[Conversation summary from session compaction]\n\nWhat was done.\n\n\
                        [Checklist]\n\n1. [ ] more\n\n[Continue the work directly from the \
                        summary above. Do not acknowledge or recap this summary.]";
        {
            let mut connection = rusqlite::Connection::open(&path).expect("open");
            connection
                .execute_batch(BASELINE_0_42)
                .expect("the baseline builds");
            stopped_before(
                &mut connection,
                "compact_boundaries_record_their_written_summary",
            );
            plant_session(&connection, &session);
            for content in [
                boundary(composed, None),
                boundary("a message of another shape", None),
                boundary(composed, Some("as written\n\n[Checklist]")),
            ] {
                plant_message_of_kind(&connection, &session, "compact_boundary", &content);
            }
        }

        let store = crate::store::Store::open(
            Some(&path),
            &Context::default(),
            crate::clock::Clock::system(),
        )
        .await
        .expect("the store migrates on open");
        let events = store
            .load_events(session.parse().expect("a uuid"))
            .await
            .expect("load");
        let written: Vec<&str> = events
            .iter()
            .map(|event| match event {
                Event::CompactBoundary { record, .. } => record.written_summary.as_str(),
                other => panic!("every row is a boundary: {other:?}"),
            })
            .collect();
        assert_eq!(written, vec![
            "What was done.",
            "",
            "as written\n\n[Checklist]"
        ]);

        let mut connection = rusqlite::Connection::open(&path).expect("reopen");
        let after = stored_messages(&connection);
        let transaction = connection.transaction().expect("transaction");
        compact_boundaries_record_their_written_summary(&transaction).expect("replay");
        transaction.commit().expect("commit");
        assert_eq!(
            stored_messages(&connection),
            after,
            "a replay finds nothing left in the old shape"
        );
    }

    /// A format 20 archive's boundaries record their summary only inside their message, so each
    /// takes the summary that message holds, and a replay over the converted archive changes
    /// nothing.
    #[test]
    fn a_format_20_archive_gives_each_boundary_the_summary_its_message_holds() {
        let mut document = serde_json::json!({
            "format_version": 20,
            "sessions": [{
                "id": "11111111-1111-4111-8111-111111111111",
                "permission": "read",
                "turns": [],
                "events": [{
                    "at": "2020-01-01T00:00:00Z",
                    "turn_id": null,
                    "copy_of": null,
                    "event": {"CompactBoundary": {
                        "summary": {"role": "user", "content": [{"type": "text", "text":
                            "[Conversation summary from session compaction]\n\nDone so far.\n\n\
                             [Post-compaction context]\n\nnow"}]},
                        "replaced_count": 2,
                        "loaded_tools_snapshot": [],
                        "checklist_snapshot": {"next_id": 1, "items": []},
                        "trigger": "manual",
                        "source": "checkpoint",
                        "memories_written": [],
                        "kept_recent": false,
                        "checkpoint": [],
                    }},
                }],
            }],
        });
        let current = u64::from(crate::store::export::SESSION_EXPORT_FORMAT_VERSION);
        assert!(bring_archive_forward(&mut document, current));
        assert_eq!(
            document["sessions"][0]["events"][0]["event"]["CompactBoundary"]["written_summary"],
            "Done so far."
        );
        // A boundary that records its summary keeps it, whatever its message holds.
        document["sessions"][0]["events"][0]["event"]["CompactBoundary"]["written_summary"] =
            "as written".into();
        let converted = document.clone();
        record_written_summaries_0_88(&mut document);
        assert_eq!(document, converted, "a replay changes nothing");
    }

    /// A boundary from before 0.93 whose compaction kept an unanswered prompt alone says it kept
    /// no recent turns, whether its copy is linked to its row or only says where it was said. One
    /// that kept more, a reply alone, or nothing it shows keeps what it says, and so does one whose
    /// lone linked copy shares its write with a row no step linked. A replay rewrites nothing.
    #[tokio::test]
    async fn a_boundary_from_before_0_93_that_kept_a_lone_prompt_kept_no_recent_turn() {
        let directory = tempfile::tempdir().expect("a directory for the store");
        let path = directory.path().join("meka.db");
        let session = uuid::Uuid::new_v4().to_string();
        let boundary = serde_json::json!({"CompactBoundary": {
            "summary": {"role": "user", "content": [{"type": "text", "text": "summary"}]},
            "replaced_count": 2,
            "loaded_tools_snapshot": [],
            "checklist_snapshot": {"next_id": 1, "items": []},
            "trigger": "reactive",
            "source": "checkpoint",
            "memories_written": [],
            "kept_recent": true,
            "checkpoint": [],
            "written_summary": "summary",
        }})
        .to_string();
        let words = r#"[{"type":"text","text":"words"}]"#;
        // Each row's kind, when it was written, and how it is a copy: linked to its row, saying
        // only where it was said, or neither.
        let rows = [
            ("compact_boundary", "t1", None),
            ("user_blocks", "t1", Some("copy_of")),
            ("user_blocks", "t2", None),
            ("compact_boundary", "t3", None),
            ("assistant", "t3", Some("copy_of")),
            ("user_blocks", "t3", Some("copy_of")),
            ("compact_boundary", "t4", None),
            ("assistant", "t4", Some("copy_of")),
            ("compact_boundary", "t5", None),
            ("user_blocks", "t6", None),
            ("compact_boundary", "t7", None),
            ("user_blocks", "t7", Some("copy_of")),
            ("user_blocks", "t7", None),
            ("compact_boundary", "t8", None),
            ("user_blocks", "t9", Some("said_at")),
        ];
        {
            let mut connection = rusqlite::Connection::open(&path).expect("open");
            connection
                .execute_batch(BASELINE_0_42)
                .expect("the baseline builds");
            stopped_before(
                &mut connection,
                "compact_boundaries_count_a_lone_prompt_as_no_recent_turn",
            );
            plant_session(&connection, &session);
            for (kind, written_at, copy) in rows {
                let content = if kind == "compact_boundary" {
                    boundary.as_str()
                } else {
                    words
                };
                connection
                    .execute(
                        "INSERT INTO messages (session_id, kind, content, created_at, copy_of, \
                         said_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                        rusqlite::params![
                            session,
                            kind,
                            content,
                            written_at,
                            (copy == Some("copy_of")).then_some(1),
                            (copy == Some("said_at")).then_some("t0"),
                        ],
                    )
                    .expect("a message to carry forward");
            }
        }

        crate::store::Store::open(
            Some(&path),
            &Context::default(),
            crate::clock::Clock::system(),
        )
        .await
        .expect("the store migrates on open");
        let mut connection = rusqlite::Connection::open(&path).expect("reopen");
        let kept: Vec<serde_json::Value> = stored_messages(&connection)
            .into_iter()
            .filter(|(kind, _)| kind == "compact_boundary")
            .map(|(_, content)| {
                serde_json::from_str::<serde_json::Value>(&content).expect("json")
                    ["CompactBoundary"]["kept_recent"]
                    .clone()
            })
            .collect();
        assert_eq!(kept, [false, true, true, true, true, false]);

        let after = stored_messages(&connection);
        let transaction = connection.transaction().expect("transaction");
        compact_boundaries_count_a_lone_prompt_as_no_recent_turn(&transaction).expect("replay");
        transaction.commit().expect("commit");
        assert_eq!(
            stored_messages(&connection),
            after,
            "a replay rewrites nothing"
        );
    }

    /// A format 26 archive's boundary that kept an unanswered prompt alone says it kept no recent
    /// turns, its copy linked or saying only where it was said, as the store's step reads it; one
    /// that kept a reply too, or whose copy shares its write with a row no step linked, keeps what
    /// it says. None is given an answer to whether a person asked for a tail, and a replay changes
    /// nothing.
    #[test]
    fn a_format_26_archive_counts_a_lone_prompt_as_no_recent_turn() {
        let boundary = serde_json::json!({"CompactBoundary": {
            "summary": {"role": "user", "content": [{"type": "text", "text": "summary"}]},
            "replaced_count": 2,
            "loaded_tools_snapshot": [],
            "checklist_snapshot": {"next_id": 1, "items": []},
            "trigger": "reactive",
            "source": "checkpoint",
            "memories_written": [],
            "kept_recent": true,
            "checkpoint": [],
            "written_summary": "summary",
        }});
        let event = |inner: serde_json::Value, at: &str, copy_of: Option<u64>| serde_json::json!({"at": at, "turn_id": null, "copy_of": copy_of, "event": inner});
        let message = |role: &str| {
            serde_json::json!({"Append": {"role": role,
                "content": [{"type": "text", "text": "words"}]}})
        };
        let mut said_alone = event(message("user"), "2020-01-01T00:00:09Z", None);
        said_alone["said_at"] = "2020-01-01T00:00:00Z".into();
        let mut document = serde_json::json!({
            "format_version": 26,
            "sessions": [{
                "id": "11111111-1111-4111-8111-111111111111",
                "permission": "read",
                "turns": [],
                "events": [
                    event(boundary.clone(), "2020-01-01T00:00:01Z", None),
                    event(message("user"), "2020-01-01T00:00:01Z", Some(0)),
                    event(message("user"), "2020-01-01T00:00:02Z", None),
                    event(boundary.clone(), "2020-01-01T00:00:03Z", None),
                    event(message("assistant"), "2020-01-01T00:00:03Z", Some(1)),
                    event(message("user"), "2020-01-01T00:00:03Z", Some(2)),
                    event(boundary.clone(), "2020-01-01T00:00:07Z", None),
                    event(message("user"), "2020-01-01T00:00:07Z", Some(2)),
                    event(message("user"), "2020-01-01T00:00:07Z", None),
                    event(boundary, "2020-01-01T00:00:08Z", None),
                    said_alone,
                ],
            }],
        });
        let current = u64::from(crate::store::export::SESSION_EXPORT_FORMAT_VERSION);
        assert!(bring_archive_forward(&mut document, current));
        let kept: Vec<&serde_json::Value> = [0, 3, 6, 9]
            .iter()
            .map(|at: &usize| {
                &document["sessions"][0]["events"][*at]["event"]["CompactBoundary"]["kept_recent"]
            })
            .collect();
        assert_eq!(kept, [false, true, true, false]);
        assert!(
            document["sessions"][0]["events"][0]["event"]["CompactBoundary"]
                .get("person_keeps_recent")
                .is_none(),
            "no answer is invented for a boundary that records none: {document}"
        );
        let converted = document.clone();
        count_lone_prompts_in_archive_0_93(&mut document);
        assert_eq!(document, converted, "a replay changes nothing");
    }

    /// A turn and a failed compaction from before 0.95 that recorded a spent login in the shell's
    /// words take the refusal it names, for an account whose name holds a quote and a backtick
    /// too, and read back as that refusal. A sentence naming two accounts, and any other, stays as
    /// it was. A replay rewrites nothing.
    #[tokio::test]
    async fn a_failure_from_before_0_95_on_a_spent_login_records_its_refusal() {
        use crate::error::{RecordedFailure, RecordedRefusal};
        let directory = tempfile::tempdir().expect("a directory for the store");
        let path = directory.path().join("meka.db");
        let session = uuid::Uuid::new_v4();
        let spent = |account: &str| {
            format!("account '{account}' must sign in again; run `meka account login {account}`")
        };
        let odd = "it's `odd`";
        let mismatched = "account 'sub' must sign in again; run `meka account login other`";
        let provider = "the provider rejected or failed this turn";
        let details = [
            spent("sub"),
            spent(odd),
            mismatched.to_string(),
            provider.to_string(),
        ];
        {
            let mut connection = rusqlite::Connection::open(&path).expect("open");
            connection
                .execute_batch(BASELINE_0_42)
                .expect("the baseline builds");
            stopped_before(&mut connection, "failures_keep_their_refusal_typed");
            plant_session(&connection, &session.to_string());
            for (at, detail) in details.iter().enumerate() {
                connection
                    .execute(
                        "INSERT INTO turns (id, session_id, source, started_at, ended_at, status, \
                         error_type, detail, permission) \
                         VALUES (?1, ?2, 'client', ?3, ?3, 'failed', 'invalid-body', ?4, 'read')",
                        rusqlite::params![
                            uuid::Uuid::new_v4().to_string(),
                            session.to_string(),
                            format!("2020-01-01T00:00:0{at}Z"),
                            detail,
                        ],
                    )
                    .expect("a turn to carry forward");
            }
            for error in [spent("sub").as_str(), provider] {
                let event = serde_json::json!({"CompactionFailed": {
                    "trigger": "manual",
                    "memories_written": [],
                    "error": error,
                }});
                connection
                    .execute(
                        "INSERT INTO messages (session_id, kind, content, created_at) \
                         VALUES (?1, 'compaction_failed', ?2, 'then')",
                        rusqlite::params![session.to_string(), event.to_string()],
                    )
                    .expect("a failed compaction to carry forward");
            }
        }

        let store = crate::store::Store::open(
            Some(&path),
            &Context::default(),
            crate::clock::Clock::system(),
        )
        .await
        .expect("the store migrates on open");
        let refusal = |account: &str| {
            RecordedFailure::Refusal(RecordedRefusal::AccountLoginSpent {
                account: account.to_string(),
            })
        };
        let failures: Vec<Option<RecordedFailure>> = store
            .turn_store()
            .load_turns(session)
            .await
            .expect("turns")
            .into_iter()
            .map(|turn| turn.error.map(|error| error.failure))
            .collect();
        assert_eq!(failures, [
            Some(refusal("sub")),
            Some(refusal(odd)),
            Some(RecordedFailure::Sentence(mismatched.to_string())),
            Some(RecordedFailure::Sentence(provider.to_string())),
        ]);
        let compactions: Vec<Option<RecordedFailure>> = store
            .load_events(session)
            .await
            .expect("events")
            .into_iter()
            .filter_map(|event| match event {
                crate::conversation::Event::CompactionFailed(failure) => Some(failure.error),
                _ => None,
            })
            .collect();
        assert_eq!(compactions, [
            Some(refusal("sub")),
            Some(RecordedFailure::Sentence(provider.to_string())),
        ]);
        drop(store);

        let mut connection = rusqlite::Connection::open(&path).expect("reopen");
        let columns = |connection: &rusqlite::Connection| -> Vec<(Option<String>, Option<String>)> {
            connection
                .prepare("SELECT detail, refusal FROM turns ORDER BY started_at")
                .expect("prepare")
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
                .expect("query")
                .collect::<rusqlite::Result<_>>()
                .expect("rows")
        };
        assert_eq!(
            columns(&connection)[0],
            (
                None,
                Some(r#"{"refusal":"account_login_spent","account":"sub"}"#.to_string())
            ),
            "the sentence goes where the refusal comes"
        );
        let after = (columns(&connection), stored_messages(&connection));
        let transaction = connection.transaction().expect("transaction");
        failures_keep_their_refusal_typed(&transaction).expect("replay");
        transaction.commit().expect("commit");
        assert_eq!(
            (columns(&connection), stored_messages(&connection)),
            after,
            "a replay rewrites nothing"
        );
    }

    /// A format 28 archive's turn and failed compaction that recorded a spent login in the shell's
    /// words take the refusal it names, in the shape an import reads; another sentence stays as it
    /// was, and a replay changes nothing.
    #[test]
    fn a_format_28_archive_records_a_spent_login_as_its_refusal() {
        use crate::error::{RecordedFailure, RecordedRefusal};
        let spent = "account 'sub' must sign in again; run `meka account login sub`";
        let provider = "the provider rejected or failed this turn";
        let turn = |id: &str, detail: &str| {
            serde_json::json!({
                "id": id, "source": "client", "started_at": "2020-01-01T00:00:00Z",
                "ended_at": "2020-01-01T00:00:01Z", "status": "failed", "stop_reason": null,
                "error_type": "invalid-body", "detail": detail, "cancel_reason": null,
                "profile": null, "permission": "read",
                "usage": {"input_tokens": 0, "output_tokens": 0,
                          "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0},
            })
        };
        let failed = |error: &str| {
            serde_json::json!({
                "at": "2020-01-01T00:00:01Z", "turn_id": null, "copy_of": null,
                "event": {"CompactionFailed": {
                    "trigger": "manual", "memories_written": [], "error": error,
                }},
            })
        };
        let mut document = serde_json::json!({
            "format_version": 28,
            "sessions": [{
                "id": "11111111-1111-4111-8111-111111111111",
                "permission": "read",
                "turns": [
                    turn("22222222-2222-4222-8222-222222222222", spent),
                    turn("33333333-3333-4333-8333-333333333333", provider),
                ],
                "events": [failed(spent), failed(provider)],
            }],
        });
        let current = u64::from(crate::store::export::SESSION_EXPORT_FORMAT_VERSION);
        assert!(bring_archive_forward(&mut document, current));
        let session = &document["sessions"][0];
        let refusal = RecordedRefusal::AccountLoginSpent {
            account: "sub".to_string(),
        };
        let turns: Vec<crate::store::export::ExportedTurn> =
            serde_json::from_value(session["turns"].clone()).expect("the turns an import reads");
        let recorded: Vec<(Option<String>, Option<RecordedRefusal>)> = turns
            .into_iter()
            .map(|turn| (turn.detail, turn.refusal))
            .collect();
        assert_eq!(recorded, [
            (None, Some(refusal.clone())),
            (Some(provider.to_string()), None),
        ]);
        let compactions: Vec<Option<RecordedFailure>> = session["events"]
            .as_array()
            .expect("events")
            .iter()
            .map(
                |event| match serde_json::from_value(event["event"].clone()).expect("an event") {
                    crate::conversation::Event::CompactionFailed(failure) => failure.error,
                    other => panic!("every event is a failed compaction: {other:?}"),
                },
            )
            .collect();
        assert_eq!(compactions, [
            Some(RecordedFailure::Refusal(refusal)),
            Some(RecordedFailure::Sentence(provider.to_string())),
        ]);
        let converted = document.clone();
        type_spent_logins_in_archive_0_95(&mut document);
        assert_eq!(document, converted, "a replay changes nothing");
    }

    /// A format 29 archive names a fire's schedule `job_id`, the one way it differs from 30: the
    /// import door reads it with `schedule_id`, in an appended message and in a repair's alike,
    /// and a replay changes nothing.
    #[tokio::test]
    async fn a_format_29_archive_names_a_fire_s_schedule_by_schedule_id() {
        use crate::{
            conversation::{ContentBlock, Event, Message, Role},
            store::export::{
                SESSION_EXPORT_FORMAT_VERSION, build_session_export, parse_session_export,
            },
        };
        fn as_format_29(value: &mut serde_json::Value) {
            match value {
                serde_json::Value::Object(object) => {
                    if let Some(id) = object.remove("schedule_id") {
                        object.insert("job_id".to_string(), id);
                    }
                    object.values_mut().for_each(as_format_29);
                }
                serde_json::Value::Array(items) => items.iter_mut().for_each(as_format_29),
                _ => {}
            }
        }
        let store = crate::store::Store::for_test().await;
        let session = store
            .create_session(None, "p".to_string())
            .await
            .expect("a session");
        let fire = ContentBlock::Scheduled {
            schedule_id: "1a2b3c4d-0000-4000-8000-000000000000".to_string(),
            prompt: "check the news".to_string(),
            text: "[Schedule 1a2b3c4d fired now]\n\ncheck the news".to_string(),
        };
        let message = Message {
            role: Role::User,
            content: vec![fire.clone()],
            provider_fields: None,
        };
        for event in [Event::Append(message.clone()), Event::Repair {
            replaced_count: 1,
            messages: vec![message],
        }] {
            store
                .save_event(session, &event, None)
                .await
                .expect("an event");
        }
        let export = build_session_export(&store, session)
            .await
            .expect("an export");
        let mut document = serde_json::to_value(&export).expect("json");
        document["format_version"] = 29.into();
        as_format_29(&mut document);
        assert!(document.to_string().contains("\"job_id\""), "{document}");

        let read = parse_session_export(document.to_string().as_bytes())
            .expect("a format 29 archive reads");
        assert_eq!(read.format_version, SESSION_EXPORT_FORMAT_VERSION);
        let blocks: Vec<&ContentBlock> = read.sessions[0]
            .events
            .iter()
            .flat_map(|exported| match &exported.event {
                Event::Append(message) => message.content.iter().collect::<Vec<_>>(),
                Event::Repair { messages, .. } => messages
                    .iter()
                    .flat_map(|message| message.content.iter())
                    .collect(),
                _ => Vec::new(),
            })
            .collect();
        assert_eq!(blocks, [&fire, &fire]);

        let current = u64::from(SESSION_EXPORT_FORMAT_VERSION);
        assert!(bring_archive_forward(&mut document, current));
        let once = document.clone();
        document["format_version"] = 29.into();
        assert!(bring_archive_forward(&mut document, current));
        assert_eq!(document, once, "a replay changes nothing");
    }

    /// A fire an archive from before 0.76 carried as text is typed by the 0.76 conversion and then
    /// names its schedule `schedule_id`, as a block of a later archive does, and the archive reads.
    #[test]
    fn a_fire_typed_from_an_old_archive_s_text_names_its_schedule_by_schedule_id() {
        let fire = "[Scheduled job 1a2b3c4d fired 2026-10-15 14:02 +00:00]\n\ncheck the news";
        let mut document = serde_json::json!({
            "format_version": 10,
            "meka_version": "0.76.0",
            "exported_at": "now",
            "root_session_id": "11111111-1111-4111-8111-111111111111",
            "blobs": [],
            "sessions": [{
                "id": "11111111-1111-4111-8111-111111111111",
                "parent_id": null,
                "created_at": "2020-01-01T00:00:00Z",
                "updated_at": "2020-01-01T00:00:00Z",
                "working_directory": "/w",
                "permission": "read",
                "capabilities_json": null,
                "approvals": false,
                "additional_workspace_directories": [],
                "subagent_spec_json": null,
                "profile": "work",
                "stats": {
                    "turns": 0,
                    "input_tokens": 0,
                    "output_tokens": 0,
                    "cache_creation_input_tokens": 0,
                    "cache_read_input_tokens": 0,
                    "redactions": 0,
                    "redacted_images": 0,
                    "redacted_bytes": 0,
                    "turn_position": {"prompt_index": 0, "turn_index": 0},
                },
                "turns": [],
                "events": [{
                    "at": "2020-01-01T00:00:00Z",
                    "turn_id": null,
                    "event": {"Append": {"role": "user", "content": [
                        {"type": "text", "text": fire},
                    ]}},
                }],
                "scratchpad_entries": {},
            }],
        });
        let current = u64::from(crate::store::export::SESSION_EXPORT_FORMAT_VERSION);
        assert!(bring_archive_forward(&mut document, current));
        assert_eq!(
            document["sessions"][0]["events"][0]["event"]["Append"]["content"],
            serde_json::json!([{
                "type": "scheduled",
                "schedule_id": "1a2b3c4d",
                "prompt": "check the news",
                "text": fire,
            }])
        );
        let export = crate::store::export::parse_session_export(document.to_string().as_bytes())
            .expect("a converted archive reads");
        assert!(matches!(
            &export.sessions[0].events[0].event,
            crate::conversation::Event::Append(message)
                if matches!(
                    &message.content[0],
                    crate::conversation::ContentBlock::Scheduled { schedule_id, .. }
                        if schedule_id == "1a2b3c4d"
                )
        ));
    }

    /// A format 19 archive's turns record no level, so each takes the one its opening event told
    /// the model, else its session's, and a replay over the converted archive changes nothing. A
    /// copy a compaction kept under a turn, and a message of results, are not its opening.
    #[test]
    fn a_format_19_archive_gives_each_turn_the_level_its_opening_told() {
        let session = "11111111-1111-4111-8111-111111111111";
        let told = "22222222-2222-4222-8222-222222222222";
        let quiet = "33333333-3333-4333-8333-333333333333";
        let kept = "44444444-4444-4444-8444-444444444444";
        let turn = |id: &str| {
            serde_json::json!({
                "id": id, "source": "client", "started_at": "2020-01-01T00:00:00Z",
                "ended_at": null, "status": null, "stop_reason": null, "error_type": null,
                "detail": null, "cancel_reason": null, "profile": null,
                "usage": {"input_tokens": 0, "output_tokens": 0,
                          "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0},
            })
        };
        let mut document = serde_json::json!({
            "format_version": 19,
            "sessions": [{
                "id": session,
                "permission": "unrestricted",
                "turns": [turn(told), turn(quiet), turn(kept)],
                "events": [{
                    "at": "2020-01-01T00:00:00Z",
                    "turn_id": told,
                    "copy_of": null,
                    "event": {"Append": {"role": "user", "content": [
                        {"type": "turn_context",
                         "text": "<context>\n[Permission context]\nLevel: workspace.\n"},
                        {"type": "text", "text": "hi"},
                    ]}},
                }, {
                    // Not a user message, which is all the store's step reads a level from.
                    "at": "2020-01-01T00:00:01Z",
                    "turn_id": quiet,
                    "copy_of": null,
                    "event": {"Append": {"role": "assistant", "content": [
                        {"type": "turn_context",
                         "text": "<context>\n[Permission context]\nLevel: none.\n"},
                    ]}},
                }, {
                    // Results, which the store keeps as rows of their own.
                    "at": "2020-01-01T00:00:02Z",
                    "turn_id": quiet,
                    "copy_of": null,
                    "event": {"Append": {"role": "user", "content": [
                        {"type": "tool_result", "tool_use_id": "t", "content": [], "is_error": false},
                        {"type": "turn_context",
                         "text": "<context>\n[Permission context]\nLevel: none.\n"},
                    ]}},
                }, {
                    // The first turn's opening, kept by the compaction that opened the third.
                    "at": "2020-01-01T00:00:03Z",
                    "turn_id": kept,
                    "copy_of": 0,
                    "event": {"Append": {"role": "user", "content": [
                        {"type": "turn_context",
                         "text": "<context>\n[Permission context]\nLevel: workspace.\n"},
                        {"type": "text", "text": "hi"},
                    ]}},
                }, {
                    "at": "2020-01-01T00:00:04Z",
                    "turn_id": kept,
                    "copy_of": null,
                    "event": {"Append": {"role": "user", "content": [
                        {"type": "turn_context",
                         "text": "<context>\n[Permission context]\nLevel: read.\n"},
                        {"type": "text", "text": "again"},
                    ]}},
                }],
            }],
        });
        let current = u64::from(crate::store::export::SESSION_EXPORT_FORMAT_VERSION);
        assert!(bring_archive_forward(&mut document, current));
        let levels: Vec<&str> = document["sessions"][0]["turns"]
            .as_array()
            .expect("turns")
            .iter()
            .map(|turn| turn["permission"].as_str().expect("a level"))
            .collect();
        assert_eq!(levels, vec!["workspace", "unrestricted", "read"]);
        // A turn that records its level keeps it, whatever its opening told the model.
        document["sessions"][0]["turns"][0]["permission"] = "none".into();
        let converted = document.clone();
        record_turn_levels_0_88(&mut document);
        assert_eq!(document, converted, "a replay changes nothing");
    }

    /// A format 15 archive's boundaries record nothing about their compaction, so each takes the
    /// commonest record on the way in, and a replay over the converted archive is a no-op.
    #[test]
    fn a_format_15_archive_takes_the_record_its_boundaries_never_wrote() {
        let mut document = serde_json::json!({
            "format_version": 15,
            "meka_version": "0.83.0",
            "exported_at": "now",
            "root_session_id": "11111111-1111-4111-8111-111111111111",
            "blobs": [],
            "sessions": [{
                "id": "11111111-1111-4111-8111-111111111111",
                "parent_id": null,
                "created_at": "2020-01-01T00:00:00Z",
                "updated_at": "2020-01-01T00:00:00Z",
                "working_directory": "/w",
                "permission": "read",
                "capabilities_json": null,
                "approvals": false,
                "additional_workspace_directories": [],
                "subagent_spec_json": null,
                "profile": "work",
                "project": "",
                "stats": {
                    "turns": 1,
                    "input_tokens": 0,
                    "output_tokens": 0,
                    "cache_creation_input_tokens": 0,
                    "cache_read_input_tokens": 0,
                    "redactions": 0,
                    "redacted_images": 0,
                    "redacted_bytes": 0,
                    "turn_position": {"prompt_index": 1, "turn_index": 1},
                },
                "turns": [],
                "events": [{
                    "at": "2020-01-01T00:00:00Z",
                    "event": {"CompactBoundary": {
                        "summary": {"role": "user", "content": [{"type": "text", "text": "s"}]},
                        "replaced_count": 2,
                        "loaded_tools_snapshot": [],
                        "checklist_snapshot": {"next_id": 1, "items": []},
                    }},
                    "turn_id": null,
                }],
                "scratchpad_entries": {},
            }],
        });
        let current = u64::from(crate::store::export::SESSION_EXPORT_FORMAT_VERSION);
        assert!(bring_archive_forward(&mut document, current));
        let boundary = &document["sessions"][0]["events"][0]["event"]["CompactBoundary"];
        assert_eq!(boundary["trigger"], "reactive");
        assert_eq!(boundary["source"], "checkpoint");
        assert_eq!(boundary["memories_written"], serde_json::json!([]));
        assert_eq!(boundary["kept_recent"], true);
        assert_eq!(boundary["checkpoint"], serde_json::json!([]));
        let export = crate::store::export::parse_session_export(document.to_string().as_bytes())
            .expect("a format 15 archive reads");
        assert_eq!(export.sessions[0].events.len(), 1);

        let once = document.clone();
        document["format_version"] = 15.into();
        assert!(bring_archive_forward(&mut document, current));
        assert_eq!(
            document, once,
            "a replay over a converted archive is a no-op"
        );
    }

    /// A format 16 archive is today's shape less an event it never wrote, so it imports as it
    /// is, under the current version.
    #[test]
    fn a_format_16_archive_imports_as_it_is() {
        let mut document = serde_json::json!({
            "format_version": 16,
            "meka_version": "0.85.0",
            "exported_at": "now",
            "root_session_id": "11111111-1111-4111-8111-111111111111",
            "blobs": [],
            "sessions": [{
                "id": "11111111-1111-4111-8111-111111111111",
                "parent_id": null,
                "created_at": "2020-01-01T00:00:00Z",
                "updated_at": "2020-01-01T00:00:00Z",
                "working_directory": "/w",
                "permission": "read",
                "capabilities_json": null,
                "approvals": false,
                "additional_workspace_directories": [],
                "subagent_spec_json": null,
                "profile": "work",
                "project": "",
                "stats": {
                    "turns": 1,
                    "input_tokens": 0,
                    "output_tokens": 0,
                    "cache_creation_input_tokens": 0,
                    "cache_read_input_tokens": 0,
                    "redactions": 0,
                    "redacted_images": 0,
                    "redacted_bytes": 0,
                    "turn_position": {"prompt_index": 1, "turn_index": 1},
                },
                "turns": [],
                "events": [{
                    "at": "2020-01-01T00:00:00Z",
                    "event": {"Repair": {"replaced_count": 1, "messages": []}},
                    "turn_id": null,
                }],
                "scratchpad_entries": {},
            }],
        });
        let mut before = document["sessions"].clone();
        // An event copies none, which an archive before 0.87 does not say, and the session names
        // no tool it called.
        before[0]["events"][0]["copy_of"] = serde_json::Value::Null;
        before[0]["stats"]["tools_used"] = serde_json::json!([]);
        let current = u64::from(crate::store::export::SESSION_EXPORT_FORMAT_VERSION);
        assert!(bring_archive_forward(&mut document, current));
        assert_eq!(document["sessions"], before, "nothing to convert");
        assert_eq!(document["format_version"], current);
        let export = crate::store::export::parse_session_export(document.to_string().as_bytes())
            .expect("a format 16 archive reads");
        assert_eq!(export.sessions[0].events.len(), 1);
    }

    /// A format 17 archive's sealed reasoning names no endpoint, and the archive cannot say which
    /// one sealed it, so it comes forward naming none and is sent nowhere.
    /// A 0.86 archive says nothing of which events are copies a compaction kept, so they are
    /// found as a store's are, the messages written with their boundary at its time and turn, and
    /// each linked to the event before the boundary that holds what it holds.
    #[test]
    fn a_format_17_archive_s_kept_copies_are_linked() {
        let message = |role: &str, text: &str, at: &str| {
            serde_json::json!({
                "at": at,
                "turn_id": null,
                "event": {"Append": {"role": role, "content": [{"type": "text", "text": text}]}},
            })
        };
        let mut document = serde_json::json!({
            "format_version": 17,
            "sessions": [{
                "events": [
                    message("user", "first", "t1"),
                    message("assistant", "one", "t2"),
                    {
                        "at": "t3",
                        "turn_id": null,
                        "event": {"CompactBoundary": {"kept_recent": true}},
                    },
                    message("assistant", "one", "t3"),
                    message("user", "next", "t4"),
                ],
            }],
        });
        let current = u64::from(crate::store::export::SESSION_EXPORT_FORMAT_VERSION);
        assert!(bring_archive_forward(&mut document, current));
        let links: Vec<&serde_json::Value> = document["sessions"][0]["events"]
            .as_array()
            .expect("events")
            .iter()
            .map(|event| &event["copy_of"])
            .collect();
        let none = serde_json::Value::Null;
        assert_eq!(links, [&none, &none, &none, &serde_json::json!(1), &none]);
    }

    /// A 0.86 archive's sealed reasoning names no endpoint, since the archive does not say which
    /// sealed it, and so is sent nowhere.
    #[test]
    fn a_format_17_archive_s_sealed_reasoning_names_no_endpoint() {
        let mut document = serde_json::json!({
            "format_version": 17,
            "meka_version": "0.86.0",
            "exported_at": "now",
            "root_session_id": "11111111-1111-4111-8111-111111111111",
            "blobs": [],
            "sessions": [{
                "id": "11111111-1111-4111-8111-111111111111",
                "parent_id": null,
                "created_at": "2020-01-01T00:00:00Z",
                "updated_at": "2020-01-01T00:00:00Z",
                "working_directory": "/w",
                "permission": "read",
                "capabilities_json": null,
                "approvals": false,
                "additional_workspace_directories": [],
                "subagent_spec_json": null,
                "profile": "work",
                "project": "",
                "stats": {
                    "turns": 1,
                    "input_tokens": 0,
                    "output_tokens": 0,
                    "cache_creation_input_tokens": 0,
                    "cache_read_input_tokens": 0,
                    "redactions": 0,
                    "redacted_images": 0,
                    "redacted_bytes": 0,
                    "turn_position": {"prompt_index": 1, "turn_index": 1},
                },
                "turns": [],
                "events": [{
                    "at": "2020-01-01T00:00:00Z",
                    "event": {"Append": {"role": "assistant", "content": [{
                        "type": "thinking",
                        "thinking": "s",
                        "opaque": {"type": "sealed", "encrypted_content": "E", "id": "rs_1"},
                    }]}},
                    "turn_id": null,
                }],
                "scratchpad_entries": {},
            }],
        });
        let current = u64::from(crate::store::export::SESSION_EXPORT_FORMAT_VERSION);
        assert!(bring_archive_forward(&mut document, current));
        let opaque =
            &document["sessions"][0]["events"][0]["event"]["Append"]["content"][0]["opaque"];
        assert!(
            opaque["origin"].is_null() && opaque.get("origin").is_some(),
            "{opaque}"
        );
        let export = crate::store::export::parse_session_export(document.to_string().as_bytes())
            .expect("a format 17 archive reads");
        assert_eq!(export.sessions[0].events.len(), 1);
    }

    /// A row written before the memory columns loads by its priority, since priority 0 was the
    /// inline band, and is verified as of its creation; the other three columns take their
    /// empty defaults. A replay leaves a row the user has since moved alone, so the conversion is
    /// tied to the column being added rather than to the step running.
    #[test]
    fn memories_written_before_load_take_it_from_their_priority() {
        let mut connection = rusqlite::Connection::open_in_memory().expect("open");
        let to_head = plan(&connection).expect("plan");
        apply(&mut connection, to_head, &Context::default()).expect("apply");
        // The shape the step converts from: the five columns gone and the version one short.
        connection
            .execute_batch(
                "ALTER TABLE schedules RENAME TO scheduled_jobs;
                 ALTER TABLE memories DROP COLUMN load;
                 ALTER TABLE memories DROP COLUMN reference_list;
                 ALTER TABLE memories DROP COLUMN source;
                 ALTER TABLE memories DROP COLUMN verified_at;
                 ALTER TABLE memories DROP COLUMN expires_at;",
            )
            .expect("the shape before the step");
        // Stamped at the step itself rather than one short of head, so the steps after it run
        // over the shape it leaves, as they do on a real upgrade from that release.
        let step = MIGRATIONS
            .iter()
            .position(|migration| {
                migration.name == "memories_carry_load_references_source_verification_and_expiry"
            })
            .expect("the step is in the ledger");
        connection
            .execute_batch(&format!("PRAGMA user_version = {step};"))
            .expect("stamped at the step");
        connection
            .execute_batch(
                "INSERT INTO memories (name, description, priority, created_at, updated_at)
                 VALUES ('rule', 'always', 0, '2024-01-01T00:00:00+00:00',
                         '2024-06-01T00:00:00+00:00'),
                        ('note', 'sometimes', 5, '2024-02-01T00:00:00+00:00',
                         '2024-06-01T00:00:00+00:00');",
            )
            .expect("two rows an older Meka wrote");

        let pending = plan(&connection).expect("plan");
        assert_eq!(pending.from as usize, step);
        apply(&mut connection, pending, &Context::default()).expect("the step runs");

        let row = |connection: &rusqlite::Connection,
                   name: &str|
         -> (String, String, String, String, Option<String>) {
            connection
                .query_row(
                    "SELECT load, reference_list, source, verified_at, expires_at
                     FROM memories WHERE name = ?1",
                    [name],
                    |row| {
                        Ok((
                            row.get(0)?,
                            row.get(1)?,
                            row.get(2)?,
                            row.get(3)?,
                            row.get(4)?,
                        ))
                    },
                )
                .expect("the row")
        };
        assert_eq!(
            row(&connection, "rule"),
            (
                "inline".to_string(),
                "[]".to_string(),
                String::new(),
                "2024-01-01T00:00:00+00:00".to_string(),
                None
            )
        );
        assert_eq!(
            row(&connection, "note"),
            (
                "index".to_string(),
                "[]".to_string(),
                String::new(),
                "2024-02-01T00:00:00+00:00".to_string(),
                None
            )
        );

        // The user moves the rule out of the band and verifies the note; a replay changes neither.
        connection
            .execute_batch(
                "UPDATE memories SET load = 'index' WHERE name = 'rule';
                 UPDATE memories SET verified_at = '2025-01-01T00:00:00+00:00' WHERE name = 'note';",
            )
            .expect("moved by hand");
        let before = (row(&connection, "rule"), row(&connection, "note"));
        let transaction = connection.transaction().expect("transaction");
        memories_carry_load_references_source_verification_and_expiry(&transaction)
            .expect("a replay");
        transaction.commit().expect("commit");
        assert_eq!(
            (row(&connection, "rule"), row(&connection, "note")),
            before,
            "a replay is a no-op"
        );
    }

    /// A store at head holding three sealed blocks that name no endpoint, as a build before 0.87
    /// wrote them: one on a session served by a ChatGPT profile, one in a turn a ChatGPT profile
    /// served on a session that runs elsewhere, and one nothing says was ChatGPT's. Stamped one
    /// step short of naming them.
    fn store_with_unnamed_sealed_reasoning() -> rusqlite::Connection {
        let mut connection = rusqlite::Connection::open_in_memory().expect("open");
        let to_head = plan(&connection).expect("plan");
        apply(&mut connection, to_head, &Context::default()).expect("apply");
        let sealed = |id: &str| {
            format!(
                r#"[{{"type":"thinking","thinking":"s","opaque":{{"type":"sealed","encrypted_content":"E","id":"{id}"}}}}]"#
            )
        };
        connection
            .execute_batch(&format!(
                "INSERT INTO sessions (id, created_at, updated_at, profile) VALUES
                     ('chatgpt', 'now', 'now', 'gpt'),
                     ('elsewhere', 'now', 'now', 'local');
                 INSERT INTO turns (id, session_id, source, started_at, profile) VALUES
                     ('served', 'elsewhere', 'client', 'now', 'gpt');
                 INSERT INTO messages (session_id, kind, content, created_at, turn_id) VALUES
                     ('chatgpt', 'assistant', '{own}', 'now', NULL),
                     ('elsewhere', 'assistant', '{served}', 'now', 'served'),
                     ('elsewhere', 'assistant', '{unknown}', 'now', NULL);
                 PRAGMA user_version = {short};",
                own = sealed("rs_own"),
                served = sealed("rs_served"),
                unknown = sealed("rs_unknown"),
                short = position_of("sealed_reasoning_names_its_endpoint"),
            ))
            .expect("the shape before the step");
        connection
    }

    /// The origin each sealed block in `connection` names, by its reasoning id.
    fn sealed_origins(connection: &rusqlite::Connection) -> Vec<(String, serde_json::Value)> {
        let mut statement = connection
            .prepare("SELECT content FROM messages ORDER BY id")
            .expect("prepare");
        statement
            .query_map([], |row| row.get::<_, String>(0))
            .expect("query")
            .map(|content| {
                let value: serde_json::Value =
                    serde_json::from_str(&content.expect("row")).expect("json");
                let opaque = &value[0]["opaque"];
                (
                    opaque["id"].as_str().expect("id").to_string(),
                    opaque.get("origin").cloned().unwrap_or_default(),
                )
            })
            .collect()
    }

    /// A block a ChatGPT profile's turn sealed names ChatGPT's endpoint, whether the session or the
    /// turn records the profile, and one nothing ties to ChatGPT names none, which sends it
    /// nowhere. A replay finds every block named and leaves it.
    #[test]
    fn sealed_reasoning_names_the_endpoint_its_profile_reached() {
        let mut connection = store_with_unnamed_sealed_reasoning();
        let context = Context::default().sealing_chatgpt_reasoning_at(vec![(
            "gpt".to_string(),
            "https://chatgpt.com".to_string(),
        )]);
        let steps = plan(&connection).expect("plan");
        apply(&mut connection, steps, &context).expect("apply");
        let named = sealed_origins(&connection);
        let chatgpt = serde_json::json!("https://chatgpt.com");
        assert_eq!(named, [
            ("rs_own".to_string(), chatgpt.clone()),
            ("rs_served".to_string(), chatgpt),
            ("rs_unknown".to_string(), serde_json::Value::Null),
        ]);

        connection
            .execute_batch(&format!(
                "PRAGMA user_version = {};",
                position_of("sealed_reasoning_names_its_endpoint")
            ))
            .expect("rewind the stamp");
        let replay = plan(&connection).expect("plan");
        apply(&mut connection, replay, &Context::default()).expect("replay");
        assert_eq!(sealed_origins(&connection), named, "a replay is a no-op");
    }

    /// Naming an endpoint from a profile needs the profiles, so a store with blocks to name is
    /// refused, and left as it was, while `config.toml` cannot be read.
    #[test]
    fn sealed_reasoning_is_not_named_while_the_config_cannot_be_read() {
        let mut connection = store_with_unnamed_sealed_reasoning();
        let steps = plan(&connection).expect("plan");
        let refused =
            apply(&mut connection, steps, &Context::on_unreadable_config()).expect_err("refused");
        assert!(refused.to_string().contains("config.toml"), "{refused}");
        let named: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE content LIKE '%\"origin\"%'",
                [],
                |row| row.get(0),
            )
            .expect("count");
        assert_eq!(named, 0, "nothing named");
        let version: i64 = connection
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .expect("version");
        assert_eq!(
            version,
            i64::try_from(position_of("sealed_reasoning_names_its_endpoint")).expect("fits")
        );
    }

    /// The copies a compaction kept before the link existed are the messages right after its
    /// boundary written in the one write with it, the boundary's time and turn, which a later row,
    /// even one repeating a kept message word for word, never shares; each is linked to the row
    /// before the boundary that holds what it holds, one whose row a sweep took stays a row of its
    /// own, and one that matches only an older row leaves the others on theirs. A replay, over a
    /// store whose column exists, links nothing again.
    #[test]
    fn copies_written_before_the_link_are_linked_to_the_rows_they_copy() {
        let mut connection = rusqlite::Connection::open_in_memory().expect("open");
        let to_head = plan(&connection).expect("plan");
        apply(&mut connection, to_head, &Context::default()).expect("apply");
        connection
            .execute_batch(
                "DROP INDEX idx_messages_copies; ALTER TABLE messages DROP COLUMN copy_of;",
            )
            .expect("the shape before the step");
        let assistant = |text: &str| format!(r#"[{{"type":"text","text":"{text}"}}]"#);
        let boundary = r#"{"CompactBoundary":{"kept_recent":true}}"#.to_string();
        let rows: Vec<(&str, &str, String, &str, Option<&str>)> = vec![
            ("kept", "user", "second".to_string(), "t1", None),
            ("kept", "assistant", assistant("two"), "t2", None),
            (
                "kept",
                "compact_boundary",
                boundary.clone(),
                "t5",
                Some("turn"),
            ),
            ("kept", "user", "second".to_string(), "t5", Some("turn")),
            ("kept", "assistant", assistant("two"), "t5", Some("turn")),
            ("kept", "user", "second".to_string(), "t6", None),
            ("kept", "assistant", assistant("two"), "t6", None),
            (
                "other",
                "compact_boundary",
                boundary.clone(),
                "t7",
                Some("turn"),
            ),
            (
                "other",
                "user",
                "same time, another turn".to_string(),
                "t7",
                None,
            ),
            (
                "swept",
                "compact_boundary",
                boundary.clone(),
                "t9",
                Some("turn"),
            ),
            (
                "swept",
                "user",
                "its row is gone".to_string(),
                "t9",
                Some("turn"),
            ),
            ("older", "user", "yes".to_string(), "t1", None),
            ("older", "assistant", assistant("noted"), "t2", None),
            ("older", "user", "go on".to_string(), "t3", None),
            ("older", "compact_boundary", boundary, "t5", Some("turn")),
            ("older", "assistant", assistant("noted"), "t5", Some("turn")),
            ("older", "user", "go on".to_string(), "t5", Some("turn")),
            ("older", "user", "yes".to_string(), "t5", Some("turn")),
        ];
        connection
            .execute_batch(
                "INSERT INTO sessions (id, created_at, updated_at) VALUES
                     ('kept', 'now', 'now'), ('other', 'now', 'now'), ('swept', 'now', 'now'),
                     ('older', 'now', 'now');
                 INSERT INTO turns (id, session_id, source, started_at)
                     VALUES ('turn', 'kept', 'client', 'now');",
            )
            .expect("sessions");
        for (session, kind, content, created_at, turn_id) in &rows {
            connection
                .execute(
                    "INSERT INTO messages (session_id, kind, content, created_at, turn_id) \
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                    rusqlite::params![session, kind, content, created_at, turn_id],
                )
                .expect("a row");
        }
        let rewind = |connection: &rusqlite::Connection| {
            connection
                .execute_batch(&format!(
                    "PRAGMA user_version = {};",
                    position_of("messages_mark_the_copies_compactions_kept")
                ))
                .expect("rewind the stamp");
        };
        rewind(&connection);
        let steps = plan(&connection).expect("plan");
        apply(&mut connection, steps, &Context::default()).expect("apply");
        let links = |connection: &rusqlite::Connection| -> Vec<Option<i64>> {
            connection
                .prepare("SELECT copy_of FROM messages ORDER BY id")
                .expect("prepare")
                .query_map([], |row| row.get::<_, Option<i64>>(0))
                .expect("query")
                .map(|link| link.expect("row"))
                .collect()
        };
        // The last of `older`'s copies repeats a row from before the others' and has none of its
        // own after them, so it pairs with nothing, and the two before it keep their rows.
        let expected = [
            None,
            None,
            None,
            Some(1),
            Some(2),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            Some(13),
            Some(14),
            None,
        ];
        assert_eq!(links(&connection), expected);

        connection
            .execute_batch("UPDATE messages SET copy_of = NULL WHERE id = 4")
            .expect("a sweep releases a copy");
        rewind(&connection);
        let replay = plan(&connection).expect("plan");
        apply(&mut connection, replay, &Context::default()).expect("replay");
        let mut released = expected;
        released[3] = None;
        assert_eq!(links(&connection), released, "a replay links nothing again");
    }

    /// A sealed block is named only where it is a thinking block's reasoning; a tool call's
    /// arguments shaped like one are the model's, and left as sent.
    #[test]
    fn the_sealed_origin_names_thinking_alone() {
        let mut message = serde_json::json!([
            {"type": "thinking", "thinking": "s",
             "opaque": {"type": "sealed", "encrypted_content": "E"}},
            {"type": "tool_use", "id": "t1", "name": "remember",
             "input": {"type": "sealed", "encrypted_content": "theirs"}},
        ]);
        assert!(name_sealed_origin_0_87(
            &mut message,
            &serde_json::json!("https://chatgpt.com")
        ));
        assert_eq!(message[0]["opaque"]["origin"], "https://chatgpt.com");
        assert!(message[1]["input"].get("origin").is_none(), "{message}");
    }

    /// Where `name` sits in the ledger, which is the `user_version` a store stopped ahead of it
    /// carries.
    fn position_of(name: &str) -> usize {
        MIGRATIONS
            .iter()
            .position(|migration| migration.name == name)
            .unwrap_or_else(|| panic!("no ledger entry named {name}"))
    }

    /// The shape the project step converts from: a store at head with `sessions.project` gone and
    /// `memories` under its old constraint, stamped one step short.
    fn store_before_projects() -> rusqlite::Connection {
        let mut connection = rusqlite::Connection::open_in_memory().expect("open");
        let to_head = plan(&connection).expect("plan");
        apply(&mut connection, to_head, &Context::default()).expect("apply");
        connection
            .execute_batch(
                "ALTER TABLE schedules RENAME TO scheduled_jobs;
                 ALTER TABLE sessions DROP COLUMN project;
                 DROP TABLE projects;
                 CREATE TABLE memories_old (
                     id INTEGER PRIMARY KEY,
                     name TEXT NOT NULL UNIQUE COLLATE NOCASE,
                     description TEXT NOT NULL,
                     tags TEXT NOT NULL DEFAULT '',
                     body TEXT NOT NULL DEFAULT '',
                     priority INTEGER NOT NULL DEFAULT 5,
                     created_at TEXT NOT NULL,
                     updated_at TEXT NOT NULL,
                     read_count INTEGER NOT NULL DEFAULT 0,
                     load TEXT NOT NULL DEFAULT 'index',
                     reference_list TEXT NOT NULL DEFAULT '[]',
                     source TEXT NOT NULL DEFAULT '',
                     verified_at TEXT NOT NULL DEFAULT '',
                     expires_at TEXT
                 );
                 DROP TABLE memories;
                 ALTER TABLE memories_old RENAME TO memories;",
            )
            .expect("the shape before the step");
        connection
            .execute_batch(&format!(
                "PRAGMA user_version = {};",
                position_of("projects_are_rows_named_by_sessions_and_memories")
            ))
            .expect("one step short of head");
        connection
    }

    /// Every memory row as the test reads it back, by id, so a rebuild that dropped a column's
    /// value or renumbered a row shows up in one comparison.
    #[derive(Debug, Clone, PartialEq, Eq)]
    struct MemoryRow {
        id: i64,
        name: String,
        project: String,
        description: String,
        tags: String,
        body: String,
        priority: i64,
        created_at: String,
        updated_at: String,
        read_count: i64,
        load: String,
        reference_list: String,
        source: String,
        verified_at: String,
        expires_at: Option<String>,
    }

    fn memory_rows(connection: &rusqlite::Connection) -> Vec<MemoryRow> {
        let mut statement = connection
            .prepare(
                "SELECT id, name, project, description, tags, body, priority, created_at,
                        updated_at, read_count, load, reference_list, source, verified_at,
                        expires_at
                 FROM memories ORDER BY id",
            )
            .expect("prepare");
        let rows = statement
            .query_map([], |row| {
                Ok(MemoryRow {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    project: row.get(2)?,
                    description: row.get(3)?,
                    tags: row.get(4)?,
                    body: row.get(5)?,
                    priority: row.get(6)?,
                    created_at: row.get(7)?,
                    updated_at: row.get(8)?,
                    read_count: row.get(9)?,
                    load: row.get(10)?,
                    reference_list: row.get(11)?,
                    source: row.get(12)?,
                    verified_at: row.get(13)?,
                    expires_at: row.get(14)?,
                })
            })
            .expect("query");
        rows.collect::<rusqlite::Result<_>>().expect("rows")
    }

    /// The rebuild carries every column of every row across with its id, a row written before the
    /// step is global, and the constraint it exists to move lets two projects hold one name while
    /// one project still cannot. A replay over the rebuilt store changes nothing.
    #[test]
    fn memories_written_before_projects_are_global_and_keep_every_column() {
        let mut connection = store_before_projects();
        connection
            .execute_batch(
                "INSERT INTO memories (id, name, description, tags, body, priority, created_at,
                                       updated_at, read_count, load, reference_list, source,
                                       verified_at, expires_at)
                 VALUES (7, 'rule', 'always', 'a b', 'the body', 0, '2024-01-01T00:00:00+00:00',
                         '2024-06-01T00:00:00+00:00', 3, 'inline', '[\"note\"]', 'user',
                         '2024-07-01T00:00:00+00:00', '2030-01-01T00:00:00+00:00'),
                        (9, 'note', 'sometimes', '', '', 5, '2024-02-01T00:00:00+00:00',
                         '2024-06-01T00:00:00+00:00', 0, 'index', '[]', '',
                         '2024-02-01T00:00:00+00:00', NULL);
                 INSERT INTO sessions (id, created_at, updated_at, working_directory)
                 VALUES ('s1', '2024-01-01T00:00:00+00:00', '2024-01-01T00:00:00+00:00', '/w');",
            )
            .expect("rows an older Meka wrote");

        let pending = plan(&connection).expect("plan");
        assert_eq!(
            pending.from as usize,
            position_of("projects_are_rows_named_by_sessions_and_memories")
        );
        apply(&mut connection, pending, &Context::default()).expect("the step runs");

        let rows = memory_rows(&connection);
        assert_eq!(rows, vec![
            MemoryRow {
                id: 7,
                name: "rule".to_string(),
                project: String::new(),
                description: "always".to_string(),
                tags: "a b".to_string(),
                body: "the body".to_string(),
                priority: 0,
                created_at: "2024-01-01T00:00:00+00:00".to_string(),
                updated_at: "2024-06-01T00:00:00+00:00".to_string(),
                read_count: 3,
                load: "inline".to_string(),
                reference_list: "[\"note\"]".to_string(),
                source: "user".to_string(),
                verified_at: "2024-07-01T00:00:00+00:00".to_string(),
                expires_at: Some("2030-01-01T00:00:00+00:00".to_string()),
            },
            MemoryRow {
                id: 9,
                name: "note".to_string(),
                project: String::new(),
                description: "sometimes".to_string(),
                tags: String::new(),
                body: String::new(),
                priority: 5,
                created_at: "2024-02-01T00:00:00+00:00".to_string(),
                updated_at: "2024-06-01T00:00:00+00:00".to_string(),
                read_count: 0,
                load: "index".to_string(),
                reference_list: "[]".to_string(),
                source: String::new(),
                verified_at: "2024-02-01T00:00:00+00:00".to_string(),
                expires_at: None,
            },
        ]);
        let session_project: String = connection
            .query_row("SELECT project FROM sessions WHERE id = 's1'", [], |row| {
                row.get(0)
            })
            .expect("the session row");
        assert_eq!(session_project, "");
        assert!(
            project_rows(&connection).is_empty(),
            "no row named a project, so the table starts empty"
        );

        // The constraint moved: one name in two projects is fine, twice in one project is not,
        // and case still does not distinguish names within a tier.
        connection
            .execute_batch(
                "INSERT INTO memories (name, project, description, created_at, updated_at)
                 VALUES ('rule', 'webdev', 'd', '2024-01-01T00:00:00+00:00', '2024-01-01T00:00:00+00:00'),
                        ('rule', 'movie', 'd', '2024-01-01T00:00:00+00:00', '2024-01-01T00:00:00+00:00');",
            )
            .expect("one name per project");
        let duplicate = connection.execute_batch(
            "INSERT INTO memories (name, project, description, created_at, updated_at)
             VALUES ('RULE', 'webdev', 'd', '2024-01-01T00:00:00+00:00', '2024-01-01T00:00:00+00:00')",
        );
        assert!(duplicate.is_err(), "a name is unique within its project");

        // The index came back with the rows: the FTS table addresses the rebuilt table and finds
        // the planted body, and the write after the open is indexed through the triggers
        // `reconcile_index` restores.
        crate::store::memory::reconcile_index(&connection).expect("reconcile");
        let hits: i64 = connection
            .query_row(
                "SELECT count(*) FROM memories_fts WHERE memories_fts MATCH 'body'",
                [],
                |row| row.get(0),
            )
            .expect("search");
        assert_eq!(hits, 1, "the rebuilt index finds the planted body");
        connection
            .execute_batch(
                "INSERT INTO memories (name, project, description, body, created_at, updated_at)
                 VALUES ('later', '', 'd', 'zebra crossing', '2024-01-01T00:00:00+00:00',
                         '2024-01-01T00:00:00+00:00')",
            )
            .expect("a write after the open");
        let hits: i64 = connection
            .query_row(
                "SELECT count(*) FROM memories_fts WHERE memories_fts MATCH 'zebra'",
                [],
                |row| row.get(0),
            )
            .expect("search");
        assert_eq!(hits, 1, "the triggers index a write after the rebuild");

        // A replay leaves the rows alone and gives every name the rows carry a project row,
        // dated by the oldest row on it; a second replay keeps the rows it finds.
        let before = memory_rows(&connection);
        for pass in 1..=2 {
            let transaction = connection.transaction().expect("transaction");
            projects_are_rows_named_by_sessions_and_memories(&transaction).expect("a replay");
            transaction.commit().expect("commit");
            assert_eq!(memory_rows(&connection), before, "replay {pass} is a no-op");
            assert_eq!(
                project_rows(&connection),
                [
                    ("movie".to_string(), "2024-01-01T00:00:00+00:00".to_string()),
                    (
                        "webdev".to_string(),
                        "2024-01-01T00:00:00+00:00".to_string()
                    ),
                ],
                "replay {pass} backfills the projects the rows name"
            );
        }
    }

    /// Every project row, by name, with when it was added.
    fn project_rows(connection: &rusqlite::Connection) -> Vec<(String, String)> {
        let mut statement = connection
            .prepare("SELECT name, created_at FROM projects ORDER BY name ASC")
            .expect("prepare");
        let rows = statement
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .expect("query");
        rows.collect::<rusqlite::Result<Vec<_>>>().expect("rows")
    }

    /// A `.dump` round trip loses `user_version`, so a store already in the project shape is
    /// classified and every step after the floor replays over it; the rows and the constraint
    /// come through untouched.
    #[test]
    fn a_project_shaped_store_that_lost_its_version_replays_to_head_unchanged() {
        let mut connection = rusqlite::Connection::open_in_memory().expect("open");
        let to_head = plan(&connection).expect("plan");
        apply(&mut connection, to_head, &Context::default()).expect("apply");
        connection
            .execute_batch(
                "INSERT INTO memories (name, project, description, created_at, updated_at)
                 VALUES ('rule', 'webdev', 'd', '2024-01-01T00:00:00+00:00', '2024-01-01T00:00:00+00:00'),
                        ('rule', '', 'd', '2024-01-01T00:00:00+00:00', '2024-01-01T00:00:00+00:00');
                 PRAGMA user_version = 0;",
            )
            .expect("a dumped and restored store");
        let before = memory_rows(&connection);
        let pending = plan(&connection).expect("an unversioned store classifies");
        assert!(pending.classified);
        apply(&mut connection, pending, &Context::default()).expect("the replay runs");
        assert_eq!(memory_rows(&connection), before);
        assert!(
            !plan(&connection).expect("plan").has_work(),
            "the replayed store is stamped at head"
        );
        assert_eq!(
            schema_fingerprint(&connection).expect("fingerprint"),
            HEAD_SCHEMA_FINGERPRINT
        );
    }
}
