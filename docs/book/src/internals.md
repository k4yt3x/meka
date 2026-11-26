# Internals

A map of the source tree for contributors: how the modules depend on each other, how one turn
travels through them, where state lives, which rules are enforced by a single named predicate, and
what each host offers. The code is the reference; this page says where to look. Every name here
was checked against the tree when it was written, so if a name is missing, `grep` for it before
assuming the page is right.

## Layering

Meka is a workspace: the `meka` binary at the root, over six library crates under `crates/`, one per
lower layer. A crate cannot name one above it and may name anything in one below it, so between
crates the compiler holds the direction: `meka` over `meka-agent`, over `meka-tools`, over
`meka-provider` and `meka-mcp` side by side, neither naming the other, over `meka-store`, over
`meka-base`.

Inside a crate the modules read top-down too. Each calls the ones below it and never the ones above
or beside it, and `tests/layering.rs` scans every `crate::` path in production code to keep it that
way. Every top-level module has a rank there, and inside one crate an edge may only point at a
strictly greater rank; between crates the ranks decide nothing, which is why `scheduler` in the
binary and `background` in `meka-tools` can share one. The tolerated list is empty, and no edge
points up by design: a tool that needs the layer above it calls a port that layer implements, as
`agent_spawn` and `agent_followup` call `meka_tools::subagent::ChildSessions`, which `runtime`
implements.

```text
crate          rank  module          holds
meka            0    main            argument parsing; picks a host or a cli handler
                1    host            the layer between a host and the agent, and the four hosts under it
                2    cli             clap definitions and one handler file per subcommand group
                2    relay           tracing output routed to the screen, or to stderr
                3    installation    the doors that edit config.toml and the credential rows: accounts, profiles, MCP servers
                4    runtime         the layer that owns sessions: a session's task, its handle and its observers, its events and their publisher, history read back as events, the child sessions agent_spawn and agent_followup ask for, the prompts a session's work asks and the files an editor serves it
                4    render          the screen's rows and markdown layout, the approval block, status lines, the one-shot's answer
                5    view            the JSON record shapes --format json and the HTTP API share
                9    scheduler       the sweep that claims due schedules, runs their gates and queues their fires
meka-agent      5    agent           the turn loop, tool dispatch, compaction, recovery
                7    prompt          the system prompt and the per-turn context block
meka-tools      6    tools           the Tool trait, the registry, the built-ins, MCP tools as Tools
                8    session         the materials a session is built from, and its live cells
                9    background      tool calls the agent starts and does not wait for
meka-mcp       10    mcp             the MCP client: connections, published tools, progress, auth
meka-provider  11    provider        the Provider trait, wire types, the registry, one backend per API
meka-store     12    store           every SQL statement, behind one connection owner
meka-base      13    frontend        the Frontend trait, its events, and the two generic frontends
               13    skills          skill discovery and loading
               13    instructions    the standing instructions file
               13    sandbox         read-only confinement for shell_execute
               14    workspace       cwd, roots, the write fence, private-directory refusals
               14    tokens          token estimates for the gauge between provider reports
               15    schedule        what a schedule is: timing, gates, the scheduler's memory
               15    oauth           PKCE, the loopback callback, the person's side of a browser login, the refresh bound
               15    turn            what a turn is: its record, who opened it and how it ended
               15    inbox           what an inbox item is: where it came from and where it stands
               15    task            what a background task is: its record and how it ended
               16    conversation    the event-log conversation and its title
               16    config          config.toml, ResolvedConfig; profile.rs holds accounts and profiles
               16    memory          the memory entry
               17    stats           per-session counters
               17    entry           what skills and memories share: an indexed entry
               17    permission      levels, the enabled set, the shared cell, the approvals switch
               17    checklist       the checklist: items, states, the open rule
               18    image           format detection and transcoding
               18    fs              private directories, atomic replace, file locks
               18    process         the one door for every process Meka starts: behind Meka for memory
               19    error           MekaError
               19    sync            locks that outlive a panic
               19    clock           the current time as a value a host hands down
               19    streams         raw stderr
               19    paths           the config and data directories
               20    text            pure text helpers: widths, columns, sizes, timestamps, unknown_name
```

`relay` is installed by `main.rs` as tracing's writer; the screen drains it, and every other
run writes it to stderr. `render` is reached only from `host` and `cli`. `text` is the lowest leaf so that `error`
can render `MekaError::ProfileNotConfigured` through `text::unknown_name`.

Put new code where its callers already are: a type read by `store` and `host` belongs in `store` or
below, never in `host`. A new module fails the test until it is given a rank.

| Module | Holds |
|--------|-------|
| `src/main.rs` | Dispatch only: parse arguments, pick a host or a CLI handler, map the exit code. |
| `build.rs` | The Windows icon resource, and `MEKA_GIT_REVISION`: the commit the binary was built from, `-dirty` included, which the screen's banner shows beside the version; absent outside a checkout unless the build's environment sets it. |
| `src/cli.rs`, `src/cli/` | The clap definitions and one handler file per subcommand group: `account`, `profile`, `project`, `session`, `recall`, `mcp`, `tool`, `skills`, `memory`, `instructions`, `schedule`, `background`. Everything that owns the stdout/stderr contract lives here; `account`, `profile` and `mcp` are the prompts, flags and listings over the doors in `src/installation/`. |
| `src/installation.rs`, `src/installation/` | The installation's editor, shared by the CLI and the HTTP API: `account.rs` writes `[accounts.<name>]` under the config file lock, moves a credential on a rename, and holds the browser login that acquires one; `profile.rs` writes `[profiles.<name>]` and takes a `ProfileChanges`; `mcp.rs` writes a `[[mcp.servers]]` entry, takes a `ServerChanges`, stores a server's secrets and runs its OAuth login behind a `LoginPrompt`. `Patch<T>` is the one tri-state every edit is spelled in: a key kept, removed or set. No prompt and no request body reaches it. |
| `src/host.rs`, `src/host/` | `host/assembly.rs` builds a session through `runtime/assembly.rs`, where `SharedDeps` holds the `Assembly` and serves the installation, a host's own part of it through `HostServing` (`meka serve`'s `[serve]` check and tokens), and keeps `record_session_change`. `host/session.rs` runs one: `ResidentSession`, `TurnGuard`, the `CancelCell`, the `Sessions` registry and its idle sweep, `fork_and_lock`, outcome claiming. `host/scheduler.rs` is `HostHooks`, `run_inbox_turns`, the turns every host runs the same way on what waits in a session's inbox, `spawn_inbox_driver`, the one inbox driver both servers spawn, `spawn_outcome_poller`, the one background-outcome poller both servers spawn, and `TurnStarter`, who started a turn. `host.rs` keeps `wait_for_shutdown_signal`, and `host/assembly.rs` `apply_recorded_bindings`, which both servers call ahead of every turn, `POST /compact` included, so a session runs on the profile and the project its row names. `host/terminal.rs` is what the screen and one-shot share: Ctrl+C, the interruptible turn. `host.rs` keeps `COMMANDS`, the slash-command table the screen offers and ACP advertises the rows with an `editor_help` of. `host/tui`, `host/oneshot`, `host/acp` and `host/http` are the hosts; `host/tui/model.rs` is the transcript the screen draws from (a bounded window of the session's log plus this run's tail), `host/tui/view.rs` how each item is drawn and the viewport, `host/tui/panel.rs` the panel a command's answer, a picker or the approval prompt opens in, `host/tui/screen.rs` the task that owns the terminal; `host/http/feed.rs` is the session feed, the SSE channel and replay ring `HttpFrontend` produces into and the stream handlers read. |
| `src/runtime.rs`, `src/runtime/` | The layer that owns sessions, between the hosts and the agent. `children.rs` is `ChildAgents`, which implements the port the `agent_*` tools call (`meka_tools::subagent::ChildSessions`): it binds a worker to its profile, writes and locks its row, builds its registry, its system prompt and its `Agent`, and runs its turn inside the call that asked. `event.rs` is what a session tells its observers, one vocabulary live and stored (`Event`, a message's parts as they are written, `Recorded` for a row once it is durable), and the `Publisher` a session's task owns: it numbers each event with an `EventId` that never repeats across a release or a restart, keeps the newest in a ring bounded by count and by size for an observer that comes back, and hands each to every `Reader` without waiting, so one that falls behind is told of its `Gap` and goes on from the newest event. `history.rs` reads a session's rows back in pages as the same `Recorded` values. `sink.rs` is what turns the engine's doings into those events: the `Sink`, the `Frontend` and the `Journal` an agent is built with, translates and sends over one bounded channel in the order the engine acts, and the `Intake`, which a session's task owns, reads each write back through `history` and answers what to publish. Only a reply's blocks and a call's result have parts, published ahead of the row that stands under them as its `preview`; every other message is published as its row. `session.rs` is the session's task, the one writer of a session's state and the one code that runs a turn's life: it lends the conversation to the turn's task by moving it in, serves in one `select` its mailbox, the sink's channel and the task it waits for, settles a turn whose task died on a task of its own, since the channel is bounded and only the session's task reads it, and says a turn has ended only once the session is idle and the turn's slot given back. It holds the session's settings as one value: a change is checked, written to the row, stored into the cell a turn reads and published as the session's record, in that order, so a write the store refuses changes nothing; before the row exists the record has the settings and no row. It stops a held turn that nobody has been attached to for the grace, and at once one whose only observer fell behind. It opens turns of its own by the rules `host::scheduler::run_inbox_turns` follows: a wake, or an item left through the handle while it is idle, gives up on the items tried before and waiting past the retry ceiling, then opens a turn on the items that wait or, when none does, on the background outcomes that are ready. When a turn ends, the work it was opened for is settled by one policy for every origin: its items are delivered, taken back on a stop, left waiting at shutdown, put off with a growing delay when waiting can help and given up on otherwise, and the outcomes it claimed and did not read are put back; then what waits opens the next turn: the items, else the outcomes, after a turn that ended well or opened on nothing; the items only after one that failed or died, since outcomes a failed turn put back are ready again at once and would fail the same way with nothing to pace them; nothing after a stop. A release hands back the outcomes no turn delivered when it asks to. `handle.rs` is `SessionHandle`, the mailbox, whose every command is sent when it is called and answered through a `Pending`, but a wake, which nobody waits on; `observer.rs` is what an observer says of itself (whether it answers approvals and their limit, which elicitations it shows, the file service it serves) and the `Subscription` it is handed, whose first event is the session's snapshot. `prompt.rs` is the session's prompts. Its turn's side is `Asking`, the `Asks` the sink is built with, which puts each question on the sink's channel behind what the engine said before asking and waits on the asking task for the answer; its session's side is `Prompts`, which the session's task owns. As it takes a question it answers it at once from the answers kept "for the session" while it is resident, refuses it with a `NobodyToAsk` notice when no observer attached could answer and the session's client does not come back to answer, or opens it; then it closes it answered, expired (an approval by the shortest limit among the observers attending, fixed as it opens; an elicitation by the MCP client's own bound), canceled a grace after the last observer that could answer left, or canceled when the work that asked was stopped or its turn ended, every one on the session's task, with one arm of its `select` for every deadline. An ask is the turn's whose task it is made on, a detached run's when made under the run's own stop, and otherwise the turn's in flight. An editor's files are no prompt: the one observer that attached with a `FileService` serves them, the asker calls it, and a write goes to the service that served its read, or fails. No host reads any of them: the hosts drive the agent through `src/host/`. `assembly.rs` is what every session is built of and how, which the hosts call through `host/assembly.rs`: the `Assembly`, what the sessions of a process share, built once; `build_session_agent`, `hydrate_conversation` and `resolve_profile_switch`; the retention sweeps; the store's path, the facts a migration of it needs from `config.toml` (`migration_context`), and the MCP client. It also holds `SharedDeps`, the `Assembly` together with the serving of the installation: every edit of `config.toml` runs through `write_installation`, under one lock, and the file is then held to what startup holds it to and served, a host's own part through the `HostServing` it set. The serving names `installation`, which so ranks below the runtime. `doors.rs` is the doors a host reaches what the process serves through without naming anything below the runtime, made once from the `Assembly` as the process opens and handed out by the `Runtime`'s accessors: `Installation`, the accounts, profiles, levels, projects and MCP server entries as served, each read at its call so an edit served since shows, with the credentials no entry claims, claimed by the file as well, an MCP entry answered as the views `meka mcp list` and `meka mcp get` print and never with a value of its environment or headers; `Mcp`, each server's state, its tools, a listing that fails refused as upstream, and a reconnect that leaves a pending server to the connector and refuses a disabled one; `Memories` and `Skills`; `Accounts`, an account's usage, identity and statistics as its provider reports them, its credential judged by the store's clock; and `Recall`, the screen's lines on a synchronous connection of its own, opened at the first ask and kept, which `Runtime::recall` answers as a `Result`. A write goes to the one function every door of its store converges on, which asks each rule once: `MemoryStore::put`, whose checks run inside the write's own transaction, and `SkillCache::write` and `SkillCache::delete`, which change the store under its lock and then have the cache read it again. No host calls them: the shell and HTTP write through their own doors, as the tools do. `tests/layering.rs` holds a host that has moved to them: one listed in `MOVED_HOSTS` names no crate below the runtime, nor the skill store's writes in `meka_base`, but as `HOST_LEDGER` allows. `process.rs` is the `Runtime`, the process: it opens the store, builds what sessions share and starts the hourly retention sweeper, and keeps the registry of the sessions resident in it, which is asked before any lock is taken, since a session's file lock refuses this process as it refuses another. `session(id)` answers the one handle of a session resident here, or opens the session in a task of its own behind a handle that exists at once, every command sent meanwhile answered by the opening's refusal if it fails; a session that is leaving is succeeded by one that opens once its lock is given up. Opening refuses a sub-agent's session before the lock, takes the lock, retires what the last holder left (a turn row with no ending closed as failed, a task row still running recorded as interrupted), reads the conversation, writes the profile and project a run asks for, builds the engine, and writes the level a run asks for last, once nothing can refuse the opening. A session created with its row is found by its id from that write. The turns the process runs at once are one count against `max_concurrent_turns`: a start is refused as `Leaving` once `begin_leaving` was called, then as `TooManyTurns` at the cap; a session whose own work met the cap waits, and a slot given back wakes every session waiting. At each admission, after the slot, a session resolves the profile and the project its row names against the installation as it is configured now, so an edit reaches a resident session at its next turn; a refusal there gives the slot back and is told to its caller alone, and a turn of the session's own refused there puts its items off by the longest wait (`put_off_for_the_longest_wait`). A session lets itself go `idle_release` after its last activity (a command served that is not a read, a turn's start or end, the registry handing it out) while it is idle, runs nothing in the background and no observer keeps it loaded; the registry's check that it was not handed out since and that no command waits for it, and the mark that it is leaving, are one step under the registry's lock. Under `delete_when_idle` a session let go for idleness is deleted when nothing in its tree is pinned or scheduled, and closed as `Deleted` only then. `shutdown` begins leaving, stops the watcher and the schedule sweep, releases every session for the server's shutdown, each giving up on a turn still running after `shutdown_grace` and settling it as a dead one, its items left waiting, aborts a session that has not ended a settle allowance later, lets no session open that has not taken its lock by then, hands back the lease of each schedule whose gate the sweep was running, stops the hourly sweeper, shuts the MCP client down, releases what the sandbox granted, checkpoints the store's write-ahead log, closes the store and waits for it (`Store::close` returns once every call handed over before it has run), and answers what it stopped and abandoned. A session's task shows its state and settings in `Live`, a turn from its announcement and a failed opening as closing, which its handle reads and `lookup` hands out without counting as activity; a task of the runtime holds it weakly (`spawn_task`) and is aborted with it. The runtime is `Clone`; dropping the last one without shutting down aborts its sessions and their turns, as a process that dies does. `catalog.rs` is the `Catalog` (`Runtime::catalog`), the one door for a stored session, resident here or dormant. Its reads (`list`, `search`, `show`, `history`, `context`, `turns`, `turn`, `blob`, `inbox`) never open a session, take its lock or wait on its mailbox: what only a session's task knows comes from `Live`, the rest from the rows, and a listing builds each record from its own row. An edit goes through the session's task when the session is resident here, sent under the registry's lock; when it is dormant the edit holds a claim in the registry, its third phase (`Editing`), which an opening waits behind as a successor waits for the session leaving, and the session's lock for the length of the edit; on a session another process holds, only a label, its title or its pin, is changed. An edit whose session closed before serving it is routed again, to the rows, so the catalog never answers that a session closed; a shutdown waits for the claims after the sessions. A session resident here makes an edit of its rows (a rewind, a fork, an export) as a flight of its own, busy with it as with a turn: the conversation is lent to the edit's task, no turn starts meanwhile, a release lets it finish, and its end is published and answered as a turn's is, the caller of a rewind or a fork told that it did not end when the session's task dies under it. A compaction between turns is a turn, with a slot and both turn events, announced as the engine says its start, and closed through the ledger's one door for a turn's ending; the catalog makes a dormant session resident for it. `edits.rs` is what both paths of an edit call: the precondition on the conversation's position, where a rewind cuts (before a turn, or so many turns back), the rewind of the conversation a session holds and of the rows of one nobody holds, and a fork, the copy made by `Store::fork_session_locked`, cut back before a turn and let go. `Live` also shows the prompts open, the checklist, the turn in flight and the gauge as the engine's cells hold it, read as the session opens, at each measurement and at each change of profile. `arrivals.rs` is the session's side of that port: an interrupt is a cell the session's task alone writes, which an interrupt left through the handle fills at once and a boundary's take, a withdrawal and the flight's end empty, and a boundary's take is a question on the sink's channel the session answers with the rows, claiming the outcomes into the turn's ledger first. So are the claim a turn's opening makes and the put-back of what a turn claimed: the session makes every claim, put-back and hand-back of an outcome itself and tells each from the rows its write answered, so every change of an outcome's row is told once, in the order it was made, and the intake reads no task row. One task of the process reads, once a second while a turn is in flight here and never otherwise, the interrupts another process left for every session whose turn is in flight, and tells each. `watcher.rs` is what waits for a session, and the schedule sweep, both absent from a process that serves nothing. At each `[schedule].poll_interval` the watcher reads the root sessions with an inbox item due and, under `[background].enabled`, the sessions resident here with an outcome that wakes a host; what this process queues is told to it at once (`Runtime::tell`), every fire the sweep queues among it. It asks the registry first and wakes a session resident here, which tells a fire as an item that arrived while it still waits; under `Serves::Unheld` it opens a session nobody holds, and that has no entry in the registry in any phase, for an item or a fire that is due, never for an outcome; what it is told of it asks of the store first. A session held elsewhere, a sub-agent's, and every session once the process is leaving are left with nothing written; an opening refused for a reason of the session's own puts its due items off by the longest wait, each only while it is as it was read, so two processes count one attempt between them. The sweep is `scheduler`'s, given the same scope, the live level `Live` shows, and the watcher to tell of each fire. `tree.rs` is a session's background runs and the door to them: `SessionRuns`, the `Runs` a session's engine is built with, which puts each request on the sink's channel for the session's task, which holds the slots and the runs in its `RunTable`, hears each run end, and stops and records every run as it closes; and `Tasks` (`Runtime::tasks`), which reaches a task by its id, through its session's task when the session is resident here and through its row otherwise. `stream.rs` is the process stream (`Runtime::subscribe`): one publisher of `ProcessEvent`s with ids and a ring of its own, fed by each resident session's `Tee` in the one call that publishes on the session's own stream (its turns, a root's prompts, its inbox changes, tasks, children and record once it has a row, and its residence, its release and the rows its close deleted) and by the runtime with what no session's task publishes (a dormant session's change, a put-off of a session nobody holds here, each MCP server's status as the client tells it), closed by a shutdown once its sessions are released, beside the claim on a finished task's announcement (`claim_announcement`) and the read of the ones nobody claimed (`unannounced`). |
| `crates/meka-agent/src/agent.rs`, `crates/meka-agent/src/` | The `Agent` and its options; `journal.rs` is the `Journal`, the one port every write to a session's rows goes through, each answered with the positions it wrote (`StoreJournal`, straight onto the store, unless the agent was built `with_journal`); `arrivals.rs` is `Arrivals`, the port a running turn learns what arrived through: the interrupt that cuts a request in flight and what a round's boundary takes (`StoreArrivals`, read from the store once a second and at each boundary, unless the agent was built `with_arrivals`); `turn.rs` runs a turn in phases (`open_turn`, `run_rounds`, `settle_turn`) and owns `TurnInput`, `dispatch.rs` executes tool calls and owns `run_admitted_call`, the one sequence a resolved call goes through, `runs.rs` is `Runs`, the port a call that detaches takes its slot from and hands its run to (the session's registry of background tasks, unless the agent was built `with_runs`), and `Run`, whose `finish` runs the call's work under its own stop and records its outcome, `compaction.rs` summarizes, `recovery.rs` decides what a failed request becomes. |
| `src/view.rs` | The record shapes `--format json` prints and the HTTP API serves, each defined once with its `From` conversion from the store or config type it shows: `SessionView`, `ProfileView`, `ProjectView`, `AccountView`, `McpServerView`, `McpToolView`, `ScheduleView`, `GateView`, `MemoryDetail`, `ToolView`, `SkillView`, `SkillDetail`. A host adds what only it can answer around the shared core by `#[serde(flatten)]`: the HTTP `SessionResponse` flattens `SessionView` under `capabilities`, `turn_in_flight`, `inbox_pending`, `requests_pending` and `checklist`; the CLI's `InstalledSkillView` and `ConfiguredToolView` flatten a core under what only a terminal should see, such as a path on this machine. Every `Option` field is omitted when absent, never `null`. |
| `crates/meka-tools/src/session.rs` | What a session is made of: `CoreMaterials` and `SessionMaterials` (what every agent and registry of a session is built from), `SessionCells` (permission, cwd, roots, session id, the project, checklist, the published profile, the context gauge, background tasks, the frontend, the session lock slot, a pending compaction), `ToolSite` (the four cells a built-in reads), `AgentOptions` and `CompactRequest`. No host and no SQL. |
| `crates/meka-provider/src/provider.rs`, `crates/meka-provider/src/` | The `Provider` trait, the wire types, `MessageAccumulator`, the registry of profiles, and one backend per API: `anthropic/messages.rs` and `anthropic/subscription.rs` over `anthropic/shared.rs`; `openai/chat_completions.rs`, `openai/responses.rs` and `openai/subscription.rs`, the last two over `openai/responses_wire.rs`. Every streaming backend reads SSE through `sse.rs`; the refresh-once rule for a rejected subscription credential is `provider::credential::send_with_one_refresh`, beside `SubscriptionCredential`, the one token-refresh-and-rejection machine both subscription backends run; `mock.rs` is the scripted provider the test suites drive. |
| `crates/meka-tools/src/tools.rs`, `crates/meka-tools/src/` | The `Tool` trait, `ToolContext`, `admit_arguments`, the registry and its builders, the gate toolset, the built-in tools, and `mcp_adapter.rs`: each remote MCP tool as a `Tool`, and the registry as a subscriber to the client's tool lists. A built-in reads the session it serves through one `ToolSite`. |
| `crates/meka-mcp/src/mcp.rs`, `crates/meka-mcp/src/` | The MCP client: `ServerEntry` per server, the connector and its reconnects, the client handler, `policy.rs` (which of a server's tools register, load eagerly, and at what level, as pure config policy), `subscriptions.rs` (what the model subscribed to, applied to every connection the entry adopts: per-URI requests on a 2025-11-25 connection, one `subscriptions/listen` stream on a 2026-07-28 one), each server's tools published to whoever subscribes (held weakly, so a session that is dropped takes its registry with it), each server's status, its state without its connection, told as it changes to the one `ServerStatusObserver` set, and its removal as a removal, progress and resource-update routing on `McpClientContext`, and auth. It never names a registry and never talks to a terminal: an interactive login goes through the `oauth::LoginPrompt` installed on the client context, which only a login run with a person at hand provides. |
| `crates/meka-store/src/store.rs`, `crates/meka-store/src/` | The store. `migrations.rs` is the append-only ledger; `locks.rs` the per-session file claim; `backup.rs` the copy taken before a migration; `export.rs` the archive format; `projects.rs` the `projects` table and the one transaction a rename or a removal is; `credentials.rs` the credential rows and the wait for another process's token refresh; `connection.rs` the store's SQLite connection, on a thread of its own that runs each closure handed to it in order; every other file owns the statements for one table family. |
| `crates/meka-base/src/schedule.rs`, `crates/meka-base/src/schedule/` | Schedules as a domain: timing, gates, and `SchedulerMemory` (`schedule/memory.rs`), the per-process record of which refusals have been reported and of which gate probes keep failing. No SQL. `src/scheduler.rs`, above the store, is the sweep that fires them. |
| `crates/meka-base/src/turn.rs`, `crates/meka-base/src/inbox.rs`, `crates/meka-base/src/task.rs` | The records the store keeps, defined below it so that every layer may hold one: `TurnRecord` with `TurnSource`, `TurnEnding` and `CancelReason`; `InboxItem` with `InboxOrigin`, `Fire` and `InboxState`; `BackgroundTask` with `TaskStatus`. The store's files of the same tables hold what reads and writes the rows. |
| `crates/meka-base/src/config.rs`, `crates/meka-base/src/config/` | `ConfigFile`, loading, `expand_env_vars` (the one `${VAR}` grammar), `ResolvedConfig`, and the vocabulary every layer reads; `mcp.rs` and `serve.rs` hold the `[mcp]` and `[serve]` schemas. `profile.rs` is `Backend`, an account and a profile as written, a profile as resolved through its account, `select_profile` and `require_profile`. Live services and probes are resolved by the host, not here. |
| `crates/meka-agent/src/prompt.rs`, `crates/meka-agent/src/prompt/world.rs` | The system prompt and `build_turn_context`, the block the model sees ahead of every user turn; `world.rs` renders the world state, whole or as the diff against what the model was last shown. |
| `crates/meka-base/src/fs.rs`, `crates/meka-base/src/oauth.rs`, `crates/meka-base/src/sync.rs`, `crates/meka-base/src/text.rs` | Private directories and the file locks; PKCE, the refresh timeout and the loopback callback; the one place a poisoned lock is recovered; and every pure text rule the surfaces share. |
| `crates/meka-base/src/clock.rs` | `Clock`, the current time as a value: every host runs on the system's, the store holds it and hands it to each handle it builds, and whatever decides or records by the time reads the store's (`store.clock().now()`), so one clock stamps a row and judges it. A test hands the store a clock that follows tokio's, and then pausing and advancing tokio's clock moves stamps, due times and timers together; such a store waits for its connection's thread on a blocking task, which a paused clock counts as work, so the clock does not jump to its next timer while the store answers. |

## One turn

A host admits the turn, the agent runs it, and everything the user sees comes back through a
`Frontend`.

1. **Admission.** A `ResidentSession` counts its work in one cell, `in_flight`, and holding the
   conversation mutex is what "a turn is in flight" means. HTTP and ACP admit a typed prompt with
   `admit_turn`, which hands back a `TurnGuard` and samples the cancel epoch; HTTP wraps it in
   `host::http::state::admit_turn` to add the process-wide cap. An inbox turn, one on a
   schedule's fire included, or an outcome delivery goes through `HostHooks::admit`, which under
   `serve` counts on the same cap and steps back for the next tick when it is full; HTTP compact
   and rewind take `claim_idle`, which refuses while anything is in flight. The screen and the
   one-shot drive one session from one thread, so they sample `cancel.admit()` themselves and take
   the conversation lock.
2. **Input.** The host builds a `TurnInput`: the typed prompt or the outcomes it carries, images,
   and the retention, which an inbox turn sets to withdraw and the HTTP turn takes from the request.
   `TurnInput::from_parts` is the empty-prompt rule, raising
   `MekaError::EmptyPrompt` before admission.
3. **The loop.** `Agent::run_turn` appends one user message of two blocks: a `TurnContext` block
   holding everything Meka injected (permission and environment context, world state, budget,
   background outcomes, the resume notice) and a `Text` block holding the words as typed. Providers
   render the first as text ahead of the second; exports, `GET /history`, replays and the title
   read the words. It then sends a `CompletionRequest` and dispatches every tool call the response
   carries. `admit_arguments` type-checks the call's arguments and takes out `background`, the flag
   that detaches it, which a tool takes only when it has a start step (`Tool::as_detachable`):
   `start_background_call` records the task, runs that step inline, so every refusal is the call's
   own result, and spawns the run it hands back. `admit_tool_call` decides run, ask or refuse. Each
   call gets a `ToolContext`:
   the session id, the tool-use id, the prompt id, the frontend and the cancellation token. Every
   request carries the conversation whole; the context ceiling and compaction are its only bound.
   The world state's `[Tool discovery]` index is bounded like the skills and memory indexes, in
   `prompt::render_tool_discovery`: summaries while the section fits 8 KB, names past it, and
   past 200 names a count that points at `tool_search`. Root agents and sub-agents share this
   per-turn renderer over their own registries. Workers receive permitted server instructions and
   granted memories here; their system prompts carry the role and granted standing instructions,
   without repeating active tool descriptions. Skill updates use the same bounded renderer as the
   initial skill index. The execution context states the active profile's image-input capability
   and whether the host can deliver later turns. `admit_tool_call` lives in `tools`, where
   `tool_search` and `tool_load` consult it to say what a call would do before the model makes it.
4. **Recovery.** A failed request goes through `TurnRecovery`, which decides between a retry, a
   degraded resend and a reported failure. A rejection that `MekaError::rejects_thinking_signature` names, Claude rejecting a
   thinking block sent back, is answered first, by a resend of the conversation since the last
   compaction with `Message::without_claude_thinking` applied, recorded as an `Event::Unsign` that
   names no message; a compaction's checkpoint and summarizer do the same to their own copies. Once a profile's retries are spent on an error that says
   the profile cannot serve (`MekaError::is_profile_unavailable`), `agent::fallback` opens that
   profile's breaker in the `ProviderRegistry`, binds the next profile in its chain the turn has not
   tried, breaker or not, and re-sends under the retry's own no-output guard; the turn's end restores the named
   profile and its row records the one that served. The published profile cell holds both the named
   profile and the one serving, so a worker spawned mid-turn binds to the named one and a repin ends
   the substitution. Compaction runs when the context gauge says so, when the
   model asks through `context_compact`, or when the user asks. A checkpoint's request carries the
   turn's own tool list, so it shares the turn's cached prefix; its guidance names the subset it may
   call, and a call to the rest is refused at dispatch. Every summary, from the checkpoint or the
   summarizer, has the same four sections: rules and authorizations, commitments and their state,
   facts established, next action; a compaction-specific focus adds emphasis within them and drops
   none. The messages received during the summarized turns are copied into the summary message by
   code, newest first within a third of the verbatim budget when there are any, so what a person
   sent never depends on the summary. A checkpoint that ends without calling `context_replace` falls
   back to the summarizer; its closing text is never taken as the summary. Every compaction restores
   full live context before the agent's next request, including memory, discovery, permission, and
   execution guidance. The world snapshot advances only after the replacement is saved. Finished
   background outcomes are not delivered again during this rebuild.
5. **Output.** Text, thinking, tool calls, approval prompts and elicitations all reach the
   user through the session's `Frontend`. The screen, the one-shot run, ACP and HTTP each
   implement it once; a
   sub-agent's `PermissionForwardingFrontend` forwards its approval prompts and notices to its
   parent's, stamped with the sub-agent asking, which `frontend::approval_asker` puts at the
   head of the screen's panel and the ACP card; `SilentFrontend` answers a call with nobody
   behind it.

## Where state lives

Non-secret settings live in `config.toml`. Secrets live in the store. Environment variables are
operational only. The store is one SQLite file, `meka.db` under `MEKA_DATA_DIR`, opened by `Store`,
and its shape is whatever the migration ledger says it is: a current store's `PRAGMA user_version`
is the number of entries in the ledger, and `HEAD_SCHEMA_FINGERPRINT` in `crates/meka-store/src/migrations.rs` pins the
columns of the tables in `HEAD_TABLES`; a migration that rolls back removes the copy taken before it, since the store is still what that copy holds. The count is the ledger's to state: `the_ledger_is_append_only` digests every entry, so read the ledger rather than this sentence for what the last ones do. The entries after `messages_are_indexed_by_kind` give sessions a title, a pin and a search index, fold every diacritic in the search indexes, and number turns. Before them, `sessions_have_an_inbox` adds the inbox table and `messages_are_indexed_by_kind` indexes a session's rows by kind so a resume finds its last `compact_boundary` row and the context block counts them without reading the whole log; before those, `names_follow_the_vocabulary` gives every table, column and index the name the vocabulary uses and drops the `provider_credentials` view and a column nothing read. That view existed for one replay: the frozen `sessions_name_their_provider` reads the name when no default profile resolves, so `classify_by_shape` classifies a store that lost its `user_version` and has no such view at the version this entry leaves it, past that step, rather than at the baseline. Before it, `sessions_record_their_context_tokens` adds the occupancy a resume checks its first turn against, `background_tasks_spell_canceled_with_one_l` rewrites a task status an earlier Meka stored as `cancelled`, and `root_rows_take_the_default_level_once_the_config_reads` stamps `[permissions].default` on a root row that still records no level and refuses to migrate while `config.toml` cannot be read.

| Table | Owner | Columns and indexes |
|-------|-------|---------------------|
| `sessions` | `crates/meka-store/src/sessions.rs` | `id`, `created_at`, `updated_at`, `parent_session_id`, `working_directory`, `permission`, `approvals`, `profile`, `capabilities_json`, `token_id`, `additional_workspace_directories_json`, `subagent_spec_json`, `context_tokens`, `title`, `pinned_at`, the eight cumulative counters `turns`, `input_tokens`, `output_tokens`, `cache_creation_input_tokens`, `cache_read_input_tokens`, `redactions`, `redacted_images`, `redacted_bytes`, the position of the last turn opened, `prompt_index` and `turn_index`, both NULL on a session that numbers nothing, and `tools_used`, the tools the session and its sub-agents have called as a JSON array, first call first, which the root writes with the counters. `idx_sessions_updated_at`, `idx_sessions_parent_session_id`. |
| `messages` | `crates/meka-store/src/sessions.rs` | `id`, `session_id`, `kind`, `content`, `created_at`, `turn_id`, `copy_of`, `said_turn_id`, `said_at`, `reply` (a reply's `ReplyRecord` as JSON, a kept copy's its original's; `NULL` on any other row and on a reply written before 0.92, unless the upgrade recovered its stop from the sentence Meka wrote in place of a reply of no words, or from its turn's `max_tokens` or `refusal`), `provider_fields` (an appended message's own fields as JSON, beside the blocks `content` holds). `idx_messages_session_id`, `idx_messages_session_id_kind`. The writer names the turn; the store never infers one from the table. |
| `turns` | `crates/meka-store/src/turns.rs` | `id`, `session_id`, `source`, `started_at`, `ended_at`, `status`, `stop_reason`, `error_type` (the kind's name, never a URI), `detail` (Meka's sentence) or `refusal` (a refusal each surface words, as JSON), the four usage counters. `idx_turns_session_started_at`, which the listing's per-row `last_turn` subquery leans on: a second per-row join would be the one to measure. |
| `account_credentials` | `crates/meka-store/src/credentials.rs` | `account`, `credentials_json`, `updated_at`. |
| `mcp_credentials` | `crates/meka-store/src/credentials.rs` | `server`, `kind`, `secret`, `updated_at`; keyed by `(server, kind)`, so a client secret and its refreshable bundle coexist. |
| `blobs`, `message_blobs` | `crates/meka-store/src/blobs.rs` | `hash`, `media_type`, `bytes`, `size_bytes`, `created_at`; and `message_id`, `hash` for which message rows reference a blob. `idx_message_blobs_hash`. |
| `scratchpad_entries` | `crates/meka-store/src/scratchpad.rs` | `session_id`, `name`, `content`, `created_at`. |
| `schedules` | `crates/meka-store/src/schedule.rs` | `id`, `session_id`, `kind`, `spec`, `prompt`, `gate_kind`, `gate_spec_json`, `gate_last_output`, `gate_permission`, `claimed_by`, `claim_expires_at`, `attempts`, `created_at`, `last_fired_at`, `next_fire_at`. `idx_schedules_next_fire_at`, `idx_schedules_session_id`. |
| `background_tasks` | `crates/meka-store/src/background.rs` | `id`, `session_id`, `tool`, `label`, `status`, `outcome`, `scratchpad_entry`, `started_at`, `finished_at`, `announced_at`, `delivered_at`, `subagent_id`. `idx_background_tasks_session_id_status`. |
| `memories`, `memories_fts` | `crates/meka-store/src/memory.rs` | `id`, `name`, `description`, `tags`, `body`, `priority`, `created_at`, `updated_at`, `read_count`. `idx_memories_priority_created_at`. The FTS index and its triggers are rebuilt to this build's definition by `reconcile_index` on every open, so they are outside the ledger's fingerprint. |
| `recall_entries` | `crates/meka-store/src/recall.rs` | The screen's recall: `id`, `command_line`, `created_at`. |

Per-process state that is not a table has an owner too: the scheduler's memory of which refusals it
has already reported, and of which gate probes keep failing, is the `SchedulerMemory` on the
`Store`; MCP progress routing and resource
updates live on the `McpClientContext`; the per-path write locks are the `WriteLocks` on the host's
`SharedDeps`, cloned into every session's `CoreMaterials`; a frontend's sticky approval answers are
its `StickyApprovals`, in memory and never persisted.

## The doors

Most defects that survive review are one rule enforced at one entry point and forgotten at a
sibling. The rules below are each written once and called from every path that reaches the thing
they guard. When adding a path, call the predicate rather than restating the rule.

| Rule | Predicate | Doors |
|------|-----------|-------|
| Whether a turn may start | `ResidentSession::admit_turn` and `claim_idle` on the one `in_flight` cell | `admit_turn`: HTTP `POST /turns` (under the process cap, `host::http::state::admit_turn`) and ACP `session/prompt`, and through `HostHooks::admit` the inbox turns and outcome deliveries in `host/scheduler.rs` (under the same cap in `serve`); `claim_idle`: HTTP compact and rewind. The screen and one-shot sample `cancel.admit()` directly. |
| Whether a second turn is refused | the conversation mutex, `try_lock` | HTTP `POST /turns` (`try_lock_owned`, 409), ACP `session/prompt` (`InvalidParams`) |
| Whether a session is idle enough to evict | `host::session::idle_on`, behind `ResidentSession::is_idle_given` and `Sessions::sweep_idle` | the HTTP GC and the ACP idle sweep |
| Whether a prompt is empty | `TurnInput::from_parts` for typed words, `TurnInput::sent` for blocks | every host, before admission |
| Whether a memory write may grow the inline tier | `store::memory::inline_budget_refusal`, judged after the statement inside the immediate transaction of `MemoryStore::write` and `write_body`, against `[memory] inline_max_bytes`; `WorldSnapshot::with_inline_max_bytes` lays the band out by the same measure | `memory_write`, `memory_edit`, `meka memory add`, `meka memory edit`, `PUT /v1/memories/{name}` |
| Whether a tool call runs, is put to the user, or is refused | `tools::admit_tool_call`, called through `Agent::run_admitted_call`, the one sequence from the level read at the enforcement site to the tool's own refusal, the approval prompt and the schema advisory | inline dispatch, the checkpoint turn in `crates/meka-agent/src/compaction.rs` |
| Whether a session row is whole | `store::whole_session_sql`, false while a fork or an import copies its rows in short transactions behind the row; `Store::delete_unfinished_copies`, through the startup sweep, takes one a crash left | the listing, session search (through `SessionReach::sql_term`), `last_session_id`, `find_sessions_by_prefix` and `all_session_ids`, the session counts of a project and a profile, and the turn sweep; a reader that names an id needs none, since a copy's id is its copier's until whole; the profile rename guard counts an unfinished copy, which runs on its row once whole; the deleting doors take every row |
| Which rows history shows | `messages.copy_of`, the row a copy a compaction kept copies: written by `Store::save_compaction` (`link_kept_copies`, which matches each kept message to the message of the view the compaction replaces that holds it, each the row it is shown as, so one the view rewrote in place pairs with the row it was said in and a turn two compactions kept is a copy of a copy, and a reader follows the chain to the row it stands for: `Store::original_positions` for the context, `taken_rows` for a rewind), carried by a fork and an archive (as a position), and cleared by `search::release_copies_of` when the turn sweep takes that row, which also indexes the copy's words; beside it `messages.said_turn_id` and `said_at` (`SaidStamp`), the turn that said a kept message and when, which every copy carries from the row it pairs with and keeps once it stands alone, so the history, the context, a rewind or a branch by turn and a turn's `messages` name that turn and time, while the row's own `turn_id` and `created_at`, the turn that wrote the copy, date it for the turn sweep and mark turn ends on the screen; `RowRange::History` (`Store::load_history`), the log pages and the search index's `indexed_words` leave a linked row out | the screen's and ACP's replays, `conversation_search`, `conversation_read`, the Markdown export, session search; the view, a rewind, a fork and the archive read every row |
| What forgets the conversation's old shape when the log is rewritten | `Agent::reset_conversation_markers`: the accepted-prefix marker, the world snapshot, the read tracker, the schema advisories, the response a compaction armed for `cc_prev_msg` (a compaction takes it first and carries it forward), the gauge and its row, and the previous request and message ids when no assistant message is left | compaction, screen `/rewind`, HTTP `POST /rewind`, a reload of what the store holds (`Agent::match_the_store`) |
| Whether a count taken on one view of the conversation cuts the other in the same place | `Agent::match_the_store`, which replaces a resident conversation with the store's when the two hold different numbers of messages; `Agent::match_the_store_after_a_failed_save` asks only once a write failed (`Agent::note_save`, which every save helper of the agent passes through, sets `store_behind`), and a reload records where the store's view first differs from what memory had sent (`unaccepted_from`), the furthest back a turn's degrade then reaches until a request is accepted; a withdrawal whose save fails is undone in memory | a rewind of a resident session through `Agent::rewind_resident` (screen `/rewind`, HTTP `POST /rewind`); after a failed save, the start of every turn, a compaction between turns, HTTP `POST /compact` and the background-outcome poller |
| Which tools a session has called | `Agent::note_tool_called`, into `SessionStats::record_tools_used`: a call counts once it reaches its tool, and a session's set is shared by its sub-agents with the counters, saved on the root's row with them, and read back on a resume | `Agent::run_admitted_call` (inline dispatch and the checkpoint's own calls, not the summary it submits); `Agent::note_tools_called`, the same rule over the context's calls, at a turn's start and in `reset_conversation_markers`, as Claude Code reads its transcript; copied by a fork and an archive; the screen's `/resume` opens the session with an agent of its own; `/fork` refuses while a sub-agent sharing the set still runs |
| Whether a turn runs on the profile its row names | `host::apply_recorded_profile`, under the conversation lock | ACP `session/prompt` and its inbox turns, HTTP `POST /turns`, `POST /compact` and its inbox turns, through `HostHooks::prepare` |
| Whether a session is a sub-agent's | `store::spawned_session_sql` in SQL; `SpawnTerms::describe` for the sentence every refusal starts with | every listing, `meka -c`, session search, the inbox driver; the refusals of the HTTP fork, the ACP fork, `POST /responses`, a schedule on it, and every builder |
| What the retention sweep may take | `EXPIRABLE`: a root by its own age, spared while a pin or a schedule sits anywhere in its tree | the retention sweep, `meka session remove --older-than-days` |
| How old a message row is, and which rows a turn sweep may take | `ROW_AGE_SQL` in `crates/meka-store/src/sessions.rs` (its turn's end, else its turn's start, else its own stamp), and only below the session's latest `compact_boundary` row; a copy of a row it takes becomes the row history shows, and a turn's record stays while a copy says it | `Store::delete_expired_turns` at startup, hourly and at each turn's start; `view_holds_a_turn_older_than`, which decides whether a retention compaction has to run first |
| What a delete locks | `Store::lock_tree`: the session and every sub-agent under it, since the cascade takes them | the sweep and `--all` (over roots, through `delete_the_unattached_among`), `session remove <id>`, `agent_delete`, the servers' deletes of a session they have not loaded |
| What `${VAR}` means in `config.toml` | `config::expand_env_vars`, one grammar (`${VAR}`, `${VAR:-default}`; an unclosed `${`, an empty name or a nested default is reported as malformed and left as written); what a miss or a malformed reference costs is the caller's: `[serve]` refuses, an MCP server is refused when it sits in `args`, `env`, `url` or `headers`, and `mcp add` skips its probe | `[serve]` tokens and URLs, every MCP server field |
| What a tool call's arguments are, and whether it detaches | `tools::admit_arguments` | dispatch, ahead of every tool |
| What a call's end is announced with | the settled result, so a surface is told what the conversation records: `Agent::announce_completions` for a round, once `save_explicit_scratchpad_results` and `persist_oversized_results` have run; the checkpoint's own `CheckpointCallCompleted`, once its save and `bound_checkpoint_result` have | a round (`run_tool_round`), a checkpoint's call (`run_checkpoint_turn`) |
| Where a call's output goes when the call names a `scratchpad` entry | `tools::scratchpad::redirect`: saved under the name with the reference left in the result, or refused for a name a parent lent | a round's calls and a checkpoint's, through `save_to_named_entry`; a background call's report, in `background_outcome`, which writes the entry with the task's end; never a result whose `ToolOutput::is_output` is unset, which `Agent::tool_result` leaves unset for a tool whose `Tool::keeps_result_inline` is true (the scratchpad's tools, the checklist's and `context_replace`) |
| What a blank or wrong-typed argument means | `crates/meka-tools/src/util.rs`: `require_str`, `optional_str`, their `_allowing_empty` forms and `string_or_list` (blank is "not given", a wrong type is refused by name, a blank list entry is dropped), with `text::deserialize_blank_as_none` for a serde-parsed tool; `tests/layering.rs` fails on a raw read outside its `RAW_ARGUMENT_READERS` ledger | every built-in's string and list arguments |
| Where a process is started, and what it is handed for memory | `process::spawn_tree` and `process::spawn_with_pre_exec` (and `process::prepare` with `process::adopt` where rmcp makes the spawn): the highest `oom_score_adj` on Linux, a job capped at the machine's memory on Windows; `tests/layering.rs` lists every spawn site in its `PROCESS_STARTERS` ledger | the shell tool, the screen's `!command`, schedule gates, stdio MCP servers and an HTTP server's `headers_helper`, the Bubblewrap smoke test, the confined Windows command |
| How a command is run, bounded and stopped | `process::run` over a `process::Tree` (a session of its own on Unix, the job on Windows; dropping it kills the tree): each stream drained under a `process::Keep` rule (a shared `OutputBudget` whose crossing ends the command, a head read to the pipe's end, or a tail with a count of what was let go), the tree killed on a stop, a timeout or a spent budget, and the drains collected within a drain timeout that keeps what they read, or at once on a stop | `shell_execute` (whose confined Windows command shares the drains), the screen's `!command`, a schedule gate's shell probe, an HTTP server's `headers_helper` |
| How a host that serves the installation writes it, and what it serves | `SharedDeps::write_installation`, the one sequence: under `installation_doors`, `installation_as_written` parses the file once and refuses one that fails to parse, holds an MCP server entry the manager refuses, or, when it changed since the last whole read, anything `ResolvedConfig::validate` refuses; the edit decides on that parse and runs its door, which undoes its own file write when a later step fails, the file being served anyway when it moved; `serve_installation` then reads the file whole, holds it to everything startup holds a file to every time (`SharedDeps::servable`: `ResolvedConfig::validate`, the `[web]` client, and on `meka serve` the `[serve]` resolution, so an edit from outside landing between the door's write and this read is never served unchecked), replaces the catalog with the `[thinking]` budget and `[session].context_window` its profiles complete with, under the provider cache's lock so no build from the old catalog is cached after it (`ProviderRegistry::resolve`), resolves device ids, brings the manager to the file's entries (restarted when the connection differs, `installation::mcp::same_connection`, or when the store's count of the server's credential writes moved, `TokenStore::mcp_credential_generations`; reconfigured in place when the tool policy alone differs, `McpClientManager::reconfigure_server`), records the read for `config_changed`, and reads the instructions again, keeping the last text when they cannot be. A credential write counts only when it changes a row. A browser login obtains its credential outside it, the MCP flow against an in-memory store, and commits through it, refused when the account or the connection it began on changed (`account::commit_login`, `mcp::commit_login`); once its commit has begun, nothing that ends logins settles it. Every MCP credential row records the endpoint it was stored for, and a connect uses it for that endpoint alone (`mcp::auth::presentable`: OAuth tokens at their canonical resource URL, a bearer or a client secret on its origin; a client secret is then sent to the token endpoint the server's metadata names, or `/token` on its origin when it publishes none); a credential is never bound to a `url` the environment leaves unresolved (`installation::mcp::endpoint_of`); a revocation is read before a clear and before any secret the same edit stores, carries the client secret stored for the grant's own origin alone, and is sent after the write commits (`mcp::auth::Revocation`, `#[must_use]`, so a door that drops one does not compile clean). A profile rename repoints the live cells of every resident session and running sub-agent (`PublishedProfile::rename_profile`, `RunningSubagents::rename_profile`), refuses only what would run on another profile (`Store::sessions_run_on_profile_name`: a root on the name, a sub-agent pinned to it), and undoes exactly what it moved (`Store::undo_profile_move`). The typed refusals' HTTP wording lives in `ProblemDetail::for_error` alone. `PUT /v1/instructions` takes the same lock through `write_instructions` | every write of the installation over HTTP: accounts, profiles, MCP add, change, remove, secret and login commits, logout; `POST /v1/config/reload`, the write with no edit; the screen's `/mcp login` and `/mcp logout` |
| What a model returned, and what a provider said about it | recorded as returned, part for part: each object to the element that stands for it (the response to the `ReplyRecord`, a Chat Completions message to its `Message`, a part to its block), keeping what nothing else holds as `provider_fields` (`provider::fields_beyond`), a stream folded as its protocol's reference client folds it (`provider::accumulate_delta`, Claude's `message_delta` and `citations_delta`, a Claude block and a Responses item in the place their `index` and `output_index` name through `StreamEvent::Place`, an item's parts in their index order (`responses_wire::Parts`), the Responses terminal `response`), without what restates the request (`responses_wire::response_fields`), and what has no element as `Unrecognized`; `Thinking.parts`, `Refusal`; how it stopped in `Stop` (`StopReason`, the provider's `word`, its `details`) inside the `ReplyRecord` of the `messages.reply` column, with the model, the profile and the usage, carried by `store::RecordedEvent` through the save doors; a cut reply whole under `ReplyCut` (`turn::cut_reply_rows`) with a `Repair` for its unrun calls; a compaction's rounds as `RecordedMessage`s, a failed one as `Event::CompactionFailed`; a kept copy restored to its row (`link_kept_copies`) with a `Repair` restating the view; what a surface shows is decided where it is drawn (`reasoning_text`, `Message::holds_no_answer`, `Message::shown_content`, `refusal_words`), a live reply's parts one at a time as they arrive (`turn::DrawOrder`) | the turn loop, the nudges, compaction, every wire's decoder, the history, the archive, a fork |
| How someone else's text of more than one line sits inside a block Meka writes | `text::quote_lines`, every line behind `> ` | a fire's gate output; a background report's task output; compaction's received messages |
| What Meka wrote into a conversation, and how a reader tells it from someone else's words | a type, never text: `ContentBlock::HarnessNote` and `Summary`, `ToolResultContent::HarnessNote`, `ImageCaption` and `LargeOutput`, `ToolUse.unparsed`; each label is rendered by one function (`conversation::harness_note_text`, `ToolResultContent::wire_part`, `ContentBlock::model_text`, compaction's summary headings, `prompt::render_inbox_item`, ACP's `notice_update`), and `tests/layering.rs` keeps every other file from spelling one through its `LABELS` ledger | every wire, the screen, ACP, the HTTP API, titles, search, compaction, the exports |
| What time it is, for whatever decides or records by it | `Clock`, which the store holds (`store.clock().now()`); `tests/layering.rs` keeps a read of the wall clock out of every file its `WALL_CLOCK_READERS` ledger does not argue for | every stamp the store writes, the agent's inbox reads and turn stamps, the retention cutoffs, the schedule sweep and the inbox driver, schedule creation, a parked prompt's expiry |
| Where a `MEKA_*` variable is read | `config::Environment::from_process` for the operational ones and `paths::Directories::from_environment` for the two that locate the installation, each called once, by `main`, which hands the two values down; `ResolvedConfig::resolve` takes them as arguments. `tests/layering.rs` keeps every other file out through its `ENVIRONMENT_READERS` ledger, and every file but `main.rs` from calling either reader | every operational override: the permission level, the standing instructions, the sandbox backend, the MCP tool timeout, and the debug-only mock switches |
| The level a call must clear | `tools::effective_permission`: the `[tools.tool_permissions]` override, else the tool's own | dispatch, the gate, `tool_load`'s listing, the catalog |
| What level a schedule's gate is checked at | `scheduler::live_permission`, reading the session row through `admit_recorded` | the sweep (`scheduler::prepare`), `meka schedule show`, the `withheld` of `GET /v1/schedules` |
| Whether a recorded level still applies | `EnabledPermissions::admit_recorded` | a resume on every host (`host/assembly.rs`, `host/http/reattach.rs`, `host/acp/session.rs`), the scheduler |
| The refusal for a level the set does not admit | `EnabledPermissions::disabled_level`, raising `MekaError::DisabledLevel` | `SharedPermission::try_set` behind `/permission`, ACP `session/set_mode` and its permission option; HTTP create and `PATCH` |
| Whether a profile name is configured | `config::require_profile`, raising `MekaError::ProfileNotConfigured` | `--profile` and `default_profile` selection, `resolve_profile_switch` and the resume repin (`host/assembly.rs`), HTTP create and `PATCH`, the provider registry, `meka profile use` |
| What a session's row may move to, and what a failed write costs | `Store::update_session` taking a `SessionPatch`; the policy is `host::record_session_change` | screen `/permission`, `/approvals`, `/cd`; ACP `session/set_mode` and `session/set_config_option`; HTTP `PATCH`; the profile switch and resume reconciliation. A patch that fails to write the level, switch, directory or roots is warned about and the command continues; one carrying a profile fails the request. The one writer below `host` is `runtime/children.rs`, recording at a follow-up the profile, project and level a worker runs on; a write that fails there fails the call. |
| Whether a working directory is accepted, and how it is spelled | `workspace::accept_cwd`, over `judge_directory`; `cwd_filter` for a listing filter | ACP `session/new`, `load`, `resume`, `fork`; screen `/cd`; HTTP create, `PATCH` and `?cwd=`; both import doors ask `judge_directory` of each directory an archive names, and leave out one it refuses |
| Whether a session accepts an image | `ResidentSession::accepts_images`, off the published profile's `vision` | HTTP `POST /turns`, ACP `session/prompt` |
| A session's title | `Conversation::title` (the first user `Append` in the log with a non-blank `Text` block or another block carrying a person's words, whitespace collapsed, `TITLE_CHARS` = 200; `TITLE_ROW_WHERE_SQL` is the same rule in SQL) | `SessionSummary`, the HTTP turn response, ACP's title update (from the resident log after a first prompt, from the row on a load, resume or fork, since a hydrated log begins at the last boundary) |
| Making a persisted session resident | `Store::open_session_row`: lock first, then read | screen and one-shot resume, `serve` re-attach (`ensure_session_loaded`), ACP `session/load` and `session/resume` |
| Whether a project exists, and what its name may be | `crates/meka-store/src/projects.rs`: `Store::require_project` refuses a name no row has with the names that do; `add_project` and `rename_project` hold a name to `entry::validate_entry_name` and refuse one taken under case folding; `remove_project` refuses while a memory or a root session names it | `--project` on a run, `/project open`, `POST`/`PATCH /v1/sessions`, the ACP option, `meka memory add --project`, session import, memory import, and the turn start of a session whose row names one |
| What a memory export is, and how it reads back | `memory::render_memory` writes a file and `memory::memory_from_export` reads one, with `split_memory_file` undoing the framing; `MEMORY_EXPORT_FORMAT_VERSION` in `export.toml`, brought forward by `store::migrations::bring_memory_file_forward`; `MemoryStore::import` writes the snapshot in one transaction under the write doors' rules | `meka memory export`, `meka memory import` |
| Which tier a memory write lands in, and whether the name is free there | `store::memory::resolve_write_tier`, inside `MemoryStore::write`'s transaction over every tier: a named tier that holds the name is an update, an unnamed one keeps the one visible row's tier or creates in the view's own, naming the tier of the one visible holder moves it, a global and a project memory never share a name, and a name in several projects is refused where no one row is meant | `memory_write`, `meka memory add`, `PUT /v1/memories/{name}`; the view each door passes is `MemoryView`, the one predicate every read, update and delete by name carries |
| What a resident session's log holds | `Store::load_conversation`: the rows from the last `compact_boundary` on (`load_view_events`), images inlined, orphaned `tool_use` dropped by a repair it saves, so the store replays the view memory holds; the whole log is read only by `load_events` for the readers that want history | every host resume through `host::hydrate_conversation`, the sub-agent follow-up |
| Forking | `Store::fork_session_locked` with `SourceLock::{Probe, Probed, HeldByCaller}` | `meka session fork` (`Probe`); screen `/fork` through `host::fork_and_lock` (`HeldByCaller`); ACP `session/fork`, which holds a resident source still under `HeldByCaller` (refusing it mid-turn) and `Probe`s a dormant one; HTTP `POST /fork`, which holds a resident source the same way and probes a dormant one first (`Store::probe_fork_source`, passed as `Probed`), so its `If-Match` and `turn_id` read the source the copy takes |
| What an HTTP caller may do | `scope::Scoped<R>` as an extractor | every handler, by its signature |
| Whether a path may be written | `workspace::WriteScope` | `file_write`, `file_edit`, `scratchpad_save_file`, `shell_execute`'s confinement |
| Whether Meka's own directories, or a process's own `/proc` entries, may be read, with the skills store as the readable part | `workspace::ReadFence` | `crates/meka-tools/src/util.rs` for the readers, `file_find`, `file_search` |
| Whether a backend reads a profile or account key | `Backend::reads_profile_key` and `reads_account_key` (in `crates/meka-base/src/config.rs`) | `profile add`, `profile set`, `account add`, the load-time warning |
| Which account a profile bills | `config::account_for` | config validation, the provider registry |
| Whether an MCP server's config may be sent at all | `ServerEntry::refused`, a field set at construction | every connect door in `crates/meka-mcp/src/connector.rs`, `ServerEntry::reconnect` |
| How an MCP connection opens, and which protocol era it speaks | `handler::http_lifecycle` (probe, then the `initialize` fallback on the same connection) and `handler::stdio_probe` (the probe alone, on a child the connector discards when it finds a legacy server, the verdict kept in `ServerEntry::legacy_era`); `ServerEntry::protocol_version` afterwards | the stdio and HTTP arms of `connector::connect_server`, `auth::connect_http_with_oauth`; `subscriptions.rs` wherever the era changes the mechanism |
| What becomes `Connected`, and what rides onto it | `ServerEntry::adopt_connection`, which refuses a connection once a shutdown has begun | the first connect, the cold-start retry, a reconnect |
| Where a server's `tools/list_changed` and `resources/updated` go | `handler::refresh_tools_after_list_changed`, `handler::record_resource_update` | the client handler's notification arms (a 2025-11-25 server's unsolicited notifications) and the listen stream's pump in `subscriptions.rs` (a 2026-07-28 server's) |
| Where a tool sits in a request | `Registered::insert` in `crates/meka-tools/src/registry.rs`: tools that are not a server's in the order they were registered, then the servers' sorted by name, so the array does not depend on when a server listed | `register`, `register_builtin`, `replace_server_tools`, the sub-agent and gate registries |
| What a server's listing puts in a registry | `ToolRegistry::replace_server_tools`, its tools and its deferred marks in one step under both locks | `mcp_adapter::apply`: every listing a session's registry is told of, and the listings `McpClientManager::connected_server_tools` holds for a sub-agent's, which asks no server |
| The rounds a request takes when a 2026-07-28 server answers `input_required` | `handler::Rounds` | `McpTool::call_tool_once`, `mcp::read_resource`, `mcp::get_prompt` |
| Whether a session is still resident | `HostHooks::still_resident` | inbox turns and outcome deliveries, once the lock is won |
| Whether a resident session is mid-turn | `ResidentSession::is_busy`: work counted on it, or its conversation held; answered without waiting | `meka serve`'s `residency_of`; no scheduler scope asks it, since a schedule is checked whatever its session is doing |
| Whether a session is this process's to serve | `is_ours` in `host/http/schedule.rs`: one this process has loaded, mid-turn or not, else one whose lock is free | `meka serve`'s scheduler scope and its inbox driver |
| Whether a turn opened on inbox items is a schedule's | `inbox::fired_schedules`: every item a fire | the turn's origin (`TurnInput::inbox`), `TurnStarter::Schedule` and the `turn.started` it names (`run_inbox_turns`) |
| Whether a fire's lateness is worth saying | `frontend::FireLateness::of`: more than a minute late, or more than one occurrence | the fire's header (`prompt::render_fire`), the `late` of `InboxAppended` and `MessageAppended`, the screen's direction |
| Whether the screen may move to another session | `refuse_a_switch_while_background_work_runs` in `host/tui/commands.rs`: no sub-agent running, and no background task of the session on screen that has not been told to stop (`BackgroundTasks::unstopped_count_all`) | `/resume`, `/fork`, ahead of every side effect |
| Which schedule a typed id names, over the stored ids | `ScheduleStore::schedule_ids_matching` | `schedule_cancel`, `/schedule cancel`, `meka schedule cancel` |
| Whether an HTTP write outlives its client | `outlives_its_client` behind `run_writes_to_completion` in `host/http.rs`: every method that is not safe (RFC 9110), on every route `HELD_ON_THE_CONNECTION` does not name; `state::Writes` counts them for the shutdown drain | every write route but `POST /turns`, whose turn runs on its own task and claims its riding outcomes there (`with_outcomes_riding`) |
| The record a session is answered and announced with | `resident_record` (its store reads in `stored_record_parts`, its assembly in `resident_record_from`) and `dormant_record` in `handlers/sessions.rs` | `GET`, create, fork, both `PATCH` paths, both rewind paths, the rename announcements |
| What a frontend answered for a file operation | `Delegation` | `file_read`, `file_edit`, `file_write` |
| Where an image's bytes rest | `crates/meka-store/src/blobs.rs`: `externalize_images` on write, `inline_blobs` on read | writes: `PreparedEvent::from_event` on the caller's thread, then `store::sessions::insert_event`, the one door into `messages`, which every writer takes (`save_event`, `save_events_atomic`, a rewind, a withdrawal, `import_sessions`); the fork copies rows that came through it; reads: `Store::load_conversation` for every resume and the sub-agent follow-up; `GET /history` and `GET /context/messages` serve the reference, `GET /blobs/{hash}` the bytes, and an export carries both |
| What a session's history holds | `LogRow::said` over the session's stretches (`Said`: a message, a compaction, a rewind, a joined prompt, or a row that says nothing), the one classifier the screen, ACP's replay and the history call, `Store::rewound` with `is_rewound` (the runs of history rows a rewind took, a kept copy standing for the row it copies, and the prompts a turn took back), and the log pages, which leave out the copies a compaction kept; `history_entries` and `Store::history_page` in `crates/meka-store/src/sessions.rs` compose them into entries | the screen's pages, ACP's `session/load` replay, `GET /v1/sessions/{id}/history`, a blocking turn's `messages` (`Store::turn_entries`), the answers of compact and rewind (`Store::history_entry`), `conversation_search` and `conversation_read` (`Store::history_messages`), session search's matches |
| What a session has run and spent | its rows of `turns`: a turn's row is written before the turn is announced and closes from the turn's ledger (`TurnLedger`, `close_from_ledger`) with its rounds and what the compactions it ran spent (`record_compaction_spend` fills the ledger), however the turn ends: in `settle_turn`, where its opening found nothing left to open on, and from the ledger alone for a turn whose task died (`Agent::settle_dead_turn`); a compaction run between turns opens a row of its own under its compaction id (`open_compaction_turn`, `close_compaction_turn`) that its boundary names; the record's `turn_count` and `usage` are those rows counted and summed (`SPENT_COLUMNS`). The `/status` counters (`SessionStats`) are the screen's alone: a sub-agent's spend and a turn that never finished reach them too | `GET /v1/sessions`, a session's record and its events, `GET /turns`, `meka session list` and `show`, `agent_list`'s turn count, the screen's turn-end rows |
| The sentence for a name that matches nothing | `text::unknown_name` | every refusal by name: profiles, accounts, MCP servers, configuration options, scopes, gates |
| How a terminal shows a time, a size, an id | `text::format_timestamp` with `Precision`, `text::format_size` with `KIB` and `MIB`, `text::ID_PREFIX` | every listing and status line; the wire keeps RFC 3339 and raw byte counts |
| The `Authorization` value for a token | `text::bearer` | every backend that sends one, and `crates/meka-store/src/credentials.rs` |
| What a sticky approval answer covers | `StickyApprovals` in `crates/meka-base/src/frontend.rs` | the screen, ACP and HTTP frontends, and the runtime's `Prompts` for a session it owns |
| How long a host waits for an approval answer | `APPROVAL_TIMEOUT` in `crates/meka-base/src/frontend.rs` (30 minutes) | the ACP and HTTP frontends; the screen has a human and no timeout; the runtime, for a prompt opened with nobody attending |
| How a notice serializes | `NoticeView` | SSE `notice`, the blocking response, the one-shot JSON report |
| How a request nobody watches asks the provider | `Agent::complete_with_retry`, setting `CompletionRequest::streaming` from the session's choice | the checkpoint, the summarizer, a turn under `--no-stream` |
| How an error inside a Chat Completions or Responses stream reads | `error::provider_stream_error_object`: what happened, then the object as it arrived, cut by `error::bounded_upstream_body` | the Chat Completions stream, a Responses `response.failed` and `error` frame |
| Which session a Claude subscription request names | `Agent::root_session_id` through `Attribution::root_session_id`: the root's own session, a worker's from its `WorkerLineage` | a turn's and a compaction's requests; an account read carries one id for the process |
| Whether an upstream's own words may reach a caller | `host::relay_provider_errors`, bounded by `error::bounded_upstream_body` | `ProblemDetail::for_error`'s `provider_response`, `acp_error_for`'s `data` |
| What a turn or a compaction failed on, as its record keeps it | `error::RecordedFailure`, from the error by `RecordedFailure::of`: Meka's sentence, or a refusal whose remedy each surface words (`RecordedRefusal`); worded only by `RecordedFailure::sentence` with the surface's wording, `MekaError::sentence` on the shell, ACP and a Markdown export, `host::http::errors::api_wording` over HTTP | written: the `turns` row (`detail` or `refusal`), `Event::CompactionFailed`, `FrontendEvent::CompactionFailed`, an archive's turns; read: `GET /turns`, a session's `last_turn`, the history, `context.compaction_failed`, a sub-agent's terminal, `meka session list` and `show`, ACP's compaction updates |
| Which URL a server may have a browser sent to | `mcp::handler::browser_url`: `http` or `https`, in its parsed form | `mcp::handler::elicit`, ahead of every host's elicitation prompt; `mcp::auth`, ahead of every `LoginPrompt::authorize_at` |
| How much of a reply is read | `error::MAX_REPLY_BYTES`, through `error::read_whole_reply` for a whole reply and `provider::sse::drive` for one streamed event; a redirect is refused ahead of either by `provider::succeeded`, since `provider::build_http_client` follows none | every provider reply, the token exchange included |
| Whether a skill's name resolves outside Meka's own store | `skills::refuse_foreign_write` / `refuse_foreign_delete`, both on `foreign_location` | `skill_write`, `skill_edit`, `skill_delete`, `meka skill add`/`remove`, `PUT`/`DELETE /v1/skills/{name}`; the `ForeignSkill` it hands back renders with the path for a local reader and without it on the wire |
| Whether an older Meka wrote the store | `crates/meka-store/src/migrations.rs` alone | nothing else may know |

### One error, one mapping per host

`MekaError` carries the refusals the doors raise: `SessionNotFound`, `TurnInFlight { doing }`,
`EmptyPrompt`, `DisabledLevel { level, enabled }`, `ProfileNotConfigured { name, known }`,
`RequestTooLarge`, beside `SessionLocked`, `SessionNotDrivable`, `Usage` and `Config`. Each host
maps the enum once, and no handler rewrites the sentence:

- HTTP: `ProblemDetail::for_error` in `host/http/errors.rs`. `SessionNotFound` is 404
  (`session-not-found`); `TurnInFlight` and `SessionLocked` are 409 (`turn-in-flight`,
  `session-locked`); `EmptyPrompt`, `DisabledLevel`, `ProfileNotConfigured`, `Usage` and `Config`
  are all 422 under `invalid-body`, so a client tells them apart by `detail`; `RequestTooLarge` is
  422 under its own `request-too-large`, because Meka refused it and there is no provider response
  behind it. The `type` URIs live under `https://meka.bot/errors/`.
- ACP: `acp_error_for` in `host/acp.rs`. Everything the caller can act on is `InvalidParams`
  (`-32602`) with the `Display` as `data`, except a login that must be redone
  (`AccountLoginSpent`), whose `Display` quotes the upstream: its `data` is its sentence, with the
  quote on the relay's terms. Everything else is `InternalError`.
- Screen: an error item in the transcript, the `Display` text.
- One-shot and CLI: the `Display` on stderr and exit code 1; 130 when the turn was interrupted.

**Two classes never travel verbatim, on either wire.** `Installation` is Meka's own sentence about
the *operator's* setup -- a `[web]` client that will not build, a `base_url` shape a backend refuses
-- so it names a path or an endpoint from `config.toml` that no caller can act on: HTTP answers a
sanitized 500 and ACP an `InternalError` with the text in the log, while the screen and the CLI print
it, since their reader is the operator. The web client is built once in `build_shared_deps`, so on
every host a bad `[web]` block fails the process at startup rather than surfacing per session.

And an upstream's own response text travels only when `[serve] relay_provider_errors` says so, which
`host::relay_provider_errors` reads once for both hosts. `for_error` attaches it as
`provider_response`; `acp_error_for` appends it to `data`; both bound it with
`error::bounded_upstream_body`. An MCP connector's reason, a `Database` and an `Io` never travel at
all, on either.

## What each host offers

The hosts do not offer the same operations, and the gaps are recorded here rather than filled.
"Run" is `meka` with `-p`, `-c`, `-r`, `--profile` and `--permission`; the one-shot is that run
with `--oneshot`.

| Operation | Screen | One-shot | ACP | HTTP | `meka session` |
|-----------|------|----------|-----|------|----------------|
| New session | at launch | at launch | `session/new` | `POST /v1/sessions` | no |
| Resume | `-c`, `-r` at launch; `/resume` | `-c`, `-r` at launch | `session/load`, `session/resume` | implicit re-attach of a dormant id on any request | no |
| Fork | `/fork` | no | `session/fork` | `POST /{id}/fork` | `fork` |
| Delete | no | no | no (`session/close` releases only) | `DELETE /{id}` | `remove` |
| Rewind | `/rewind` | no | no | `POST /{id}/rewind` | `rewind` |
| Compact | `/compact` | automatic only | automatic only | `POST /{id}/compact` | no |
| Export | `/export` (Markdown) | no | no | `GET /{id}/export` | `export` |
| Import | no | no | no | `POST /v1/sessions/import` | `import` |
| Profile switch | `/profile` | `--profile` at launch | `session/set_config_option` | `PATCH` `profile` | no; `meka -r --profile` repins |
| Level switch | `/permission`, Shift+Tab | `--permission` at launch | `session/set_mode`, config option | `PATCH` `permission`, live | no |
| Approvals | `/approvals` | config only | `session/set_config_option` | `PATCH` `approvals`, live | no |
| List, show | `/session`, `/status` | no | `session/list` | `GET`, `GET /{id}` | `list`, `show` |
| Cancel a turn | Esc, Ctrl+C | Ctrl+C | `session/cancel` | `POST /{id}/cancel` | no |

The screen and the one-shot share `COMMANDS` in `host.rs` for what a slash command is; ACP advertises
the three rows with an `editor_help` (`/mcp`, `/status`, `/usage`) as `available_commands`.

### Mid-turn

Only HTTP and ACP can receive a request while a turn holds the session, and the two answer
differently by design.

- **HTTP refuses what needs the turn to end.** A `PATCH` naming `working_directory` or `profile`, `DELETE`,
  fork, compact and rewind check `in_flight` (or fail `claim_idle`) and return 409 with `type`
  `https://meka.bot/errors/turn-in-flight`, through `turn_in_flight_conflict` and
  `ProblemDetail::for_error(MekaError::TurnInFlight)`. A second `POST /turns` on the session gets
  the same 409. The `detail` names what was refused (`doing`), and a `session_id` member carries
  the id. A `PATCH` naming only `permission` or `approvals` writes the cells and the row without
  waiting, the same three steps ACP takes below. `POST /v1/sessions/{id}/inbox` never refuses for a turn in flight: it writes an
  `inbox_items` row (`crates/meka-store/src/inbox.rs`) and wakes the driver (`host::scheduler::spawn_inbox_driver`,
  which `meka serve` and `meka acp` spawn; the screen's host loop drains its one session's inbox
  itself, through `TuiHooks::drain_inbox`, when its watcher or a fire wakes it and after a typed
  turn, a skill, an MCP prompt or a compaction). The row reaches
  the model at one of four places, all in `Agent::run_attributed_turn` so no host door can forget
  one: a `steer` or an `interrupt` at a round boundary, after a tool round's results or after a
  reply that would have ended the turn, in the same user message or the one that follows the reply,
  stamped `appended_at` by the same transaction (`save_events_atomic_marking_inbox`); an `interrupt` the moment it lands while a provider call
  is in flight; any class at the opening of the next turn a person or a background outcome
  starts, after the words; or as the opening message of a turn the driver starts
  (`host::scheduler::run_inbox_turns`) when the session is idle, which opens on the items the
  driver took and no later arrival, since its origin and the ids its `turn.started` names were
  decided from that read. The opening keeps what `stands_for_any` of them: the same item, or a
  fire under the id an occurrence that joined it while the turn was starting has given it (a join
  keeps the item's `created_at`, so a fire queued after the one handed in was withdrawn is not
  taken for it). It tells the driver what it took (`InboxTaken`), and
  a stop or a failure is dealt with on those, as they are after the turn. The item is `delivered` where `last_accepted_len` is stamped, which is the
  request the provider accepted, and `FrontendEvent::InboxDelivered` is what the feed and the
  webhook relay.
- **A schedule's fire is an inbox item.** The sweep (`scheduler::run_due`, one `prepare` per due
  schedule) claims the occurrence, runs the gate, and makes one write, `ScheduleStore::queue_fire`:
  in one transaction it closes the claim (`close_claim_in`, which advances the schedule or retires a
  one-shot and records `last_fired_at` and the gate's baseline) and, only if that took, queues the
  fire (`store::inbox::queue_fire_in`). The row is a `steer` whose origin is typed in columns of its
  own (`schedule_id`, `gate_output`, `occurrences`, `due_at`, `fired_at`), decoded as
  `InboxOrigin::Fire` and never read back out of its text. An occurrence whose schedule has a fire
  still pending joins it: `occurrences` grows, `gate_output` and `fired_at` are replaced, and the row
  takes a new id, so a turn that read it under the old id and stamps it by that id stamps nothing,
  and the next pause reads the fire whole; `QueuedFire::replaces` is the old id. The host's callback
  runs once the write has committed: `meka serve`'s `announce_fire` sends `schedule.fired` and wakes
  its driver, `meka acp` wakes its driver, the screen's sweep sends `UiEvent::Wake`. From there a
  fire is read as any item is, rendered by `prompt::render_fire` into a `ContentBlock::Scheduled`
  (`inbox_block`). `ScheduleStore::delete_schedule` withdraws every fire of the schedule no
  request has delivered (`withdraw_fires_in`) in the delete's own transaction, and answers what it
  withdrew (`CanceledSchedule`, its ids parsed once the delete has committed, so a damaged row
  still cancels), which a door with a feed says: `DELETE /v1/schedules/{schedule_id}` pushes
  `inbox.withdrawn`, and the `schedule_cancel` tool emits `FrontendEvent::InboxWithdrawn`, which
  `meka serve` relays as the same event. A withdrawal and a delivery are separate stamps: a fire
  withdrawn while its text is in the conversation is still stamped delivered when a provider
  accepts the request carrying it (`InboxStore::mark_delivered`), and loses `appended_at` when
  its message leaves the log instead (`reset_pending_in`, `reset_appended_in`). A prompt taken
  back clears both stamps of the items it carried (`reset_pending_in`): the provider accepts a
  request before the turn has kept anything of the reply, so an item delivered in between is
  offered again, where a rewind (`reset_appended_in`) offers only what no request delivered. A
  screen on its way out gives back only the lease of a gate its stopped sweep was running
  (`SchedulerMemory::take_gates_cut_short`, `ScheduleStore::give_back_gates_cut_short`).
- **An interrupt is decided by the loop, never by a host.** Each provider call runs under a child
  of the turn's token, and `watch_for_interrupts` polls the inbox once a second
  (`INTERRUPT_POLL_INTERVAL`) and cancels the child when an `interrupt` row is pending: polled
  rather than signaled, so a parent's `agent_steer` on a running worker needs no registry to reach
  it. The call returns as it does on a stop, and `absorb_interrupt` reads the tokens to tell the
  two apart. What streamed is kept through `without_tool_use`, the items follow as the next user
  message, and the loop `continue`s in the same turn. Nothing streamed means the items join the
  user message that was cut, as a withdrawal and a re-append in one write, so the log still ends
  on an appended turn opening and `withdraw_unanswered_prompt` takes the items back with the prompt
  if the turn then fails before the provider accepts anything. A tool round is never cut.
- **ACP applies the level and the switch, and refuses the rest.** `session/set_mode` and the
  permission and approvals options of `session/set_config_option` write the cells without taking the
  conversation mutex, so an editor toggle takes effect on the very next tool call, and then record
  the row. The profile option `try_lock`s the conversation first and refuses with `InvalidParams`
  (`TurnInFlight { doing: "switch profile" }`) so that a switch refused for a turn in flight leaves
  the row where it was. A second `session/prompt` is refused `InvalidParams`
  (`TurnInFlight { doing: "prompt" }`), and so is a `session/fork` of the session
  (`TurnInFlight { doing: "fork the session" }`), which `try_lock`s the conversation the same way
  and holds it across the copy.

## Frontends

Eight things implement or stand in for `Frontend`: `TuiFrontend` (`host/tui/frontend.rs`, the
screen), `PlainFrontend` (`host/oneshot/frontend.rs`, the plain one-shot), `AcpFrontend`
(`host/acp/frontend.rs`), `HttpFrontend` (`host/http/http_frontend.rs`, which records for the
blocking response and broadcasts to SSE through `host/http/sse.rs`), `JsonFrontend`
(`host/oneshot.rs`, `--format json`), `SilentFrontend` and `PermissionForwardingFrontend`
(`crates/meka-base/src/frontend.rs`; the latter forwards notices and approval prompts to the
parent's frontend and drops the rest), and the runtime's `Sink` (`src/runtime/sink.rs`), which no
host uses yet. Where the hosts' frontends differ:

| Event | Screen | ACP | HTTP stream | HTTP blocking | One-shot JSON | Silent |
|-------|------|-----|-------------|---------------|---------------|--------|
| `Notice` info / warn | a dim `•` row, or a yellow `!` row | `notice` at severity `info` / `warning` when the client advertised `session.notices`, else an agent-message chunk prefixed `[Meka]` / `[Meka warn]` | `notice` event (`NoticeView`) | `notices[]` | `notices[]` | dropped |
| `McpProgress` | the running call's progress line under its row | `tracing::info!` | `tool_call.progress` event | dropped | dropped | dropped |
| `CompactionStarted` / `CompactionFailed` | the working row's word while nothing more specific is said; a failure is the command's or the turn's to report | `compaction_update` `in_progress`, then `failed` or `cancelled`, for a client that advertised `session.compaction`; otherwise a `think` card opened, then closed as failed | `context.compacting` / `context.compaction_failed` events | dropped | dropped | dropped |
| `Compacted` | the `→← Context compacted` rule, which opens to the record's headline and departures, the checkpoint's rounds and the summary as written, live and on a replay of the log alike | `compaction_update` `completed` with the summary and the record in `_meta.compaction`, or the card closed under the record's headline for a client without the entry, its first report on a replay, which then sends the record's checkpoint calls as `CheckpointCallCompleted` does | `context.compacted` event | dropped; `GET /history` carries the record on the compaction's item, `GET /context/messages` on the summary | `compactions[]` | dropped |
| `CheckpointCallCompleted` (a compaction checkpoint's call finished) | dropped: the compaction's row shows the checkpoint from its record once it lands | a finished `tool_call` under `<compaction id>/<n>`, or the update that completes the card the call's approval prompt opened | dropped: `GET /history` carries the record | dropped | dropped | dropped |
| `ToolCallDropped` (a call nothing will run: its round was cut or recovered from, or a retried stream did not bring it again) | the call's row goes, found by its id and whether it had started | the card of one that had started closed `failed`, a terminal it opened ended | dropped: the turn's terminal settles it | dropped | dropped | dropped |
| Approval with nobody to ask | warn `approval_refused_without_asking`, deny (the screen is gone) | asks the client; deny after `APPROVAL_TIMEOUT`, `Canceled` on cancel | `approval.requested` event while a streaming client or a feed reader with `attend=true` is there; deny after `APPROVAL_TIMEOUT`, `Canceled` when the last of them leaves; refused with a warn notice otherwise, unless the session declared `answers_prompts_on_return` and no request holds the turn, in which case it parks and waits out `APPROVAL_TIMEOUT` | as HTTP stream: a feed attendee answers a JSON request's prompt too; without one, warn notice, deny, the same capability aside | warn `approval_refused_without_asking`, deny | deny; the notice goes nowhere |
| Elicitation | asks the screen; warn `elicitation_declined` and decline when it is gone | `elicitation/create`; warn `elicitation_declined` and decline when the client lacks the mode or two sessions have calls in flight on the server | warn `elicitation_declined`, decline | same | trait default: warn `elicitation_declined`, decline | same, dropped |
| `NoAnswer` (a reply with no words and no call) | a `The model returned no answer` row, as a replay of the log says it | dropped: the turn's stop says how it ended | dropped | dropped: `messages` holds the reply as returned | dropped; the plain one-shot warns on stderr | dropped |
| `ReplyStopped` (a reply that made calls stopped for a reason a round does not) | a row saying how, `Reply hit the output limit`, after the round's results, as a replay says it | dropped: the protocol has no place for it | dropped | dropped | dropped | dropped |
| `RedactedThinking` (a thinking block the provider withheld) | a `[redacted thinking]` thinking row | a thought chunk in the same words | `thinking.redacted` event, with `supports_reasoning_stream` | dropped: `messages` carries the `redacted_thinking` block | dropped | dropped |
| `TurnOpened` (the level a turn opened under) | the turn's prompts take the level's color on their bar | dropped: the protocol has no place for it | dropped: the turn's record carries it | the in-flight turn's `permission` | dropped | dropped |
| `InboxAppended` (inbox items added behind a round's results, a nudge or a prompt an interrupt cut) | each item another client posted drawn as a prompt where it lands; one the screen enqueued itself is already drawn; a fire a dim `• Schedule <id> fired …` row, with the lateness the event's `late` carries | `UserMessageChunk` per item, a fire's included | dropped: `inbox.delivered` says it, and the messages hold its words | dropped | dropped | dropped |
| `MessageAppended` (the message a turn opens with, whoever opened it, or one appended whole after a reply or an interrupt) | a dim `• Schedule <id> fired: …` (with the lateness the event's `late` carries) or `• Background task <id> …` row per fire or report block; an inbox item another client posted is drawn as a prompt with its `(steer)` note, one the screen enqueued itself is already drawn; the person's words are drawn as typed | `UserMessageChunk` per `scheduled` or `inbox` block; a `background_report` block is a finished tool call for each task, the task under `_meta.background`; the editor's own words are not echoed | `message.appended` event (`MessageBody`), re-issued with `resumed: true` to a client joining mid-turn | the opening, first in `messages[]` | a paragraph break | dropped |
| Inbox turn failure (a turn the host opened on inbox items, a fire's included) | a red `■` row, `! Interrupted` on a cancel; then `• Trying … again at …` while its items wait for another try, `! Gave up on …` for each one given up on | warn notice `Schedule '<id>' failed: ...` (one schedule's fires), `The scheduled turn failed: ...` (several), `The inbox turn failed: ...`; info `… was interrupted.`; then info `Trying … again at …` or warn `Gave up on …` | the turn's terminal; `inbox.deferred` or `inbox.failed` on the feed and the webhooks; the `turn.finished` or `turn.failed` webhook | same webhooks | no inbox driver | n/a |

The inbox-turn failure row comes from each host's `HostHooks` (`finished`, `inbox_deferred`,
`inbox_given_up`) rather than its `Frontend`, in `host/tui.rs`, `host/acp/schedule.rs` and
`host/http/schedule.rs`, worded by `host::scheduler::deferral_notice` and `give_up_notice`. A fire
takes no hook of its own: the agent emits `InboxAppended` or `MessageAppended` where it appends one,
which is the one place every door passes, so a fire a client's turn reads is announced as one that
opens a turn is.

The ACP frontend sends each tool call under an id `CallIds` (`host/acp/frontend.rs`) gives it, since
a provider may give one id to every call or reuse its ids each round: the provider's own id the
first time the session sends it, else one minted with a token unique to the frontend, and always a
minted one when the session was opened as `EditorThread::Inherited` (resume, fork, a reopen after
the idle sweep), whose thread the editor already holds. Every event about a call after its
`ToolCallStarted`, an approval prompt's `PromptedCall::Announced` included, goes under that id, the
oldest still running under the provider's id, and `session/load`'s replay goes through the same
`CallIds`, so a live call after it is told apart from the replayed ones. A sub-agent's activity goes
under the id its `agent_spawn` card had when the sub-agent started (`AcpFrontend::for_subagent`). A
call `ToolCallDropped` names, or one still running at `TurnEnded`, is closed `failed`, unless a
`session/cancel` stopped the turn, which the client marks. A call in the background shows nothing
live, its call having returned: a command streams no output (`OutputRelay::for_call`) and a
sub-agent rolls no activity into the card, both because `ToolContext::live_call_id` is `None`.

## Building

The root `Cargo.toml` is the workspace and the `meka` package; its default members are every
crate, so a plain `cargo build`, `test`, `clippy` or `doc` at the root covers all of them, and the
version, the dependencies' versions and the lints are stated there once.

Two Cargo features shape a build. `serve`, on by default, is `meka serve`: the HTTP API and the
dependencies only it needs, so `--no-default-features` builds a Meka without one; `src/host/http.rs`
is behind `cfg(feature = "serve")`. `mock-provider` compiles in `crates/meka-provider/src/mock.rs`,
the scripted provider the test suites drive every host with; debug builds carry it regardless, and
CI enables it so a release-profile build is testable too. A shipped artifact is built without it. At
run time, `MEKA_MOCK_PROVIDER=1` selects that provider on every host and `MEKA_MOCK_PROVIDER_SCRIPT`
names the JSON script it plays back; both reach `ResolvedConfig::resolve` in the
`config::Environment` that `main` read, like every other operational `MEKA_*` variable, and are
acted on by `host::build_shared_deps`.

The integration crates are gated on the same fact: `tests/acp.rs` and `tests/cli.rs` carry
`#![cfg(any(debug_assertions, feature = "mock-provider"))]`; `tests/serve.rs` and
`tests/multiprocess.rs` add `feature = "serve"`; `tests/tui_pty.rs` adds `unix`. Only
`tests/layering.rs` runs unconditionally. A module's unit tests are a file of their own
beside it (`tests.rs` in the directory named for the module, in whichever crate holds it), which
the module declares under `#[cfg(test)]`. They open the store with
`Store::for_test()`, an in-memory database at the current schema, and a test that needs an
installation builds a `paths::Directories` over a temporary directory; only `main` reads the real
one from the environment. A test-only item that another crate's tests borrow is behind its crate's
`testing` feature, which only a dev-dependency turns on. The integration crates share
`tests/harness/support.rs`, whose `Install` is a temporary root with a config directory, a data
directory and a work directory; `Install::env` points a `meka` command at it (`MEKA_CONFIG_DIR`,
`MEKA_DATA_DIR`, `HOME`, `XDG_*`, `MEKA_MOCK_PROVIDER=1`, the script when one was written) and
`Install::meka(args)` builds one.

The exact gate CI runs is in `AGENTS.md` under "Build gate"; run it before declaring a change done,
since clippy and rustdoc deny warnings there and not locally. The one-shot conversion for a 0.45
`config.toml`, `migrate-0.45-to-0.46.py`, is not in the repository: like the 0.42 script before it,
it is attached to its release as an asset by hand and carries its own `--self-test` fixture.
