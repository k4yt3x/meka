# Internals

A map of the source tree for contributors: who decides each thing that is true of a session or a
turn, how the crates and modules depend on each other, how one turn travels through them, where
state lives, which rules still sit at several doors, and what each host offers. The code is the
reference and this page says where to look: when a name here is not in the tree, the tree is right.

## Who owns what

Each row names the only code that may decide its concept, whichever host is attached. A row that
names two owners is a concept the code decides in two places.

| Concept | Owner | Where |
|---------|-------|-------|
| A turn's lifecycle, for every origin | the session's task, `Session`, which `open` starts | `crates/meka-runtime/src/session.rs` |
| Whether a session is busy | `State`, shown to readers as the `SessionState` in `Live` | `crates/meka-runtime/src/session.rs` |
| The conversation in memory | `State::Idle`, lent to the turn's task (`run_turn`) and handed back with its result | `crates/meka-runtime/src/session.rs` |
| Whether a turn may start | `Session::admit` (idle, a slot, its profile and project); then `Agent::admit_turn` (required MCP servers, images), which waits the MCP grace unless the turn's input carries the `GraceWaited` that `Agent::ensure_ready_for_turn` answered the claim of its outcomes, so a turn waits it once | `crates/meka-runtime/src/session.rs`, `crates/meka-agent/src/turn.rs` |
| What a turn runs on | `Session::resolve_at_admission`, from the row, at every admission; a row moved under a resident session onto a profile this process has not read, by another process or by a rename written here and not served, is refused as `ProfileNotServed`, whose remedy is to read `config.toml` again | `crates/meka-runtime/src/session.rs` |
| The process-wide turn cap | `Slots`, the runtime's `TurnSlots` | `crates/meka-runtime/src/process.rs` |
| Stopping a turn, and why | the door used, never the host: `SessionHandle::stop` and `Catalog::stop` (`client`); a release, `SessionHandle::release` or `release_within` (`abandoned`, `server_shutdown` once the process is leaving, `Leave::reason`); `Runtime::stop_for_leaving` (`server_shutdown`); the session's own (`abandoned` for a held turn's request gone, `sse_lag`, `parent`) | `crates/meka-runtime/src/handle.rs`, `crates/meka-runtime/src/tree.rs`, `crates/meka-runtime/src/session.rs` |
| A session's settings, and what a busy session refuses | `check_change`, applied by the session's task or, for a dormant row, the catalog; `Session::idle_for` for an edit | `crates/meka-runtime/src/session.rs` |
| What becomes of the work a turn was opened for | `Session::settle_work`, by `CancelReason::is_holder_gone` for a stopped turn, however its task then ended: after a stop somebody asked for, what it was opened on is taken back and what else waits opens the next turn at once; when whoever held the session went, it all waits and nothing opens, and so it does when the store refused a write the settle owed an item, for the watcher's poll to find | `crates/meka-runtime/src/session.rs`, `crates/meka-base/src/turn.rs` |
| What waits for a session | `Watcher`, which wakes the session; its own `wake` opens the turn | `crates/meka-runtime/src/watcher.rs`, `crates/meka-runtime/src/session.rs` |
| A background run | `RunTable`, reached through `SessionRuns` and `Tasks` | `crates/meka-runtime/src/tree.rs` |
| A sub-agent | `SessionChildren`, its parent holding it in `Children` | `crates/meka-runtime/src/tree.rs` |
| What a tree of sessions shares | the root session's task, the one writer of its level and its approvals switch (`Checked::apply`); a sub-agent reads the root's cells through `SharedPermission::with_ceiling`, and a change of its own is refused (`refuse_a_spawned_session`) | `crates/meka-runtime/src/session.rs`, `crates/meka-base/src/permission.rs` |
| What observers are told | `Publisher`, fed by the session's `Intake` from the `Sink` | `crates/meka-runtime/src/event.rs`, `crates/meka-runtime/src/sink.rs` |
| Every write to a session's rows | `Journal` | `crates/meka-agent/src/journal.rs` |
| Prompts, who may answer, remembered answers | `Prompts`, with `approval_limit` and `StickyApprovals` | `crates/meka-runtime/src/prompt.rs` |
| What a session's row records of who answers its prompts | `recorded_answers`, the one read of `capabilities_json` a host makes, which HTTP shows as `capabilities`; its stored shape is `meka_store::export::RecordedAnswers`, read only whole, which an import holds an archive's sessions to as well; the opening of a session alone warns of a record that cannot be read | `crates/meka-runtime/src/process.rs`, `crates/meka-store/src/export.rs` |
| Making a session resident | `Runtime::session_with`, under the `Registry` | `crates/meka-runtime/src/process.rs` |
| Letting a session go | `Session::idle_check` for idleness; a release (`SessionHandle::release`, `SessionHandle::release_within`) otherwise, given the process's grace by whatever asks for the session behind it (`behind`, in `crates/meka-runtime/src/process.rs`) when it named none | `crates/meka-runtime/src/session.rs`, `crates/meka-runtime/src/handle.rs` |
| Operations on a stored session | `Catalog`, over the edits both of its paths call | `crates/meka-runtime/src/catalog.rs`, `crates/meka-runtime/src/edits.rs` |
| Sessions created and deleted, as events | `ProcessStream` (`Runtime::subscribe`) | `crates/meka-runtime/src/stream.rs` |
| Whether a schedule may be created | `plant`: the level, the gate at it, the next occurrence and the row with its cap, for both doors after what only each knows (`Schedules::create` for every host: scheduling enabled, the prompt, the session, a sub-agent's, the live level; `schedule_create` for the model, which words each refusal for it and says the level's and the gate's ahead of an approval, and hands over its session's registry: a gate on a tool the agent does not reach with nobody asked (`RegistryHandle::reaches_unasked`) is refused as one on a name no tool has, since the process runs a gate's tool whatever the session is shown) | `crates/meka-tools/src/schedule.rs`, `crates/meka-runtime/src/schedules.rs` |
| A schedule's fire | `run_due`, the sweep the watcher runs | `crates/meka-runtime/src/scheduler.rs` |
| Editing the installation | the doors of `installation` | `crates/meka-runtime/src/installation.rs` |
| Applying a config edit to the running process | `Runtime::apply`, through `SharedDeps::write_installation` | `crates/meka-runtime/src/apply.rs`, `crates/meka-runtime/src/assembly.rs` |
| A browser login | `Logins` (`Runtime::logins`) | `crates/meka-runtime/src/login.rs` |
| Whether a tool call runs | `admit_tool_call`, asked of a tool in hand through `ToolRegistry::admission_of`, by `Agent::run_admitted_call` | `crates/meka-tools/src/tools.rs`, `crates/meka-agent/src/dispatch.rs` |
| Whether a prompt is empty | `TurnInput::words`, `TurnInput::sent` | `crates/meka-runtime/src/handle.rs` |
| What time it is | `Clock`, held by the store | `crates/meka-base/src/clock.rs` |
| Process exit | `main`, after its host's `Runtime::shutdown` | `crates/meka/src/main.rs`, `crates/meka-runtime/src/process.rs` |

A host translates requests into commands (on a `SessionHandle`, the `Catalog` and the doors the
`Runtime` hands out), presents what it reads from a `Subscription` or the process stream, and relays
answers to prompts (`SessionHandle::answer`) and, for ACP, the editor's files (`FileService`). A
host crate declares `meka-runtime`, `meka-host` and `meka-base` alone, and
`crates/meka/tests/layering.rs` holds every file in `HOSTS`, the one-shot and the CLI among them, to
the same rule but as `HOST_LEDGER` allows. The CLI is a process of its own: its commands run on
`Runtime::for_commands`, in which no session opens (`MekaError::OpensNoSession`), and act on the
store, the installation and a dormant session under its lock; `meka session compact` alone runs a
turn, so it opens a runtime as the one-shot does. What lives in another process is out of its reach:
a session held there is refused as `SessionLocked`, but for a label (its title or its pin).

Three of these owners are held as the one caller of what they call, by `SINGLE_CALLERS` in
`crates/meka/tests/layering.rs`: `Agent::run_turn` is called from
`crates/meka-runtime/src/session.rs` alone, `Store::open_session_row` from
`crates/meka-runtime/src/process.rs` alone, and `process::exit` from `crates/meka/src/main.rs`
alone. A second caller fails the test until the ledger argues for it.

## Layering

Meka is a workspace of twelve crates under `crates/`: the `meka` binary's, `crates/meka`, over
eleven library crates, one per lower layer. A crate cannot name one above it and may name anything
in one below it, so between crates the compiler holds the direction: `meka` over `meka-http`,
`meka-acp` and `meka-tui` side by side, over `meka-host`, over `meka-runtime`, over `meka-agent`,
over `meka-tools`, over `meka-provider` and `meka-mcp` side by side, neither naming the other, over
`meka-store`, over `meka-base`.

Inside a crate the modules read top-down too. Each calls the ones below it and never the ones above
or beside it, and `crates/meka/tests/layering.rs` scans every `crate::` path in production code to
keep it that way. Every top-level module has a rank there, and inside one crate an edge may only
point at a strictly greater rank; between crates the ranks decide nothing, which is why `scheduler`
in `meka-runtime` and `background` in `meka-tools` can share one. The tolerated list is empty, and
no edge points up by design: a tool that needs the layer above it calls a port that layer
implements, as `agent_spawn` and `agent_followup` call `meka_tools::subagent::ChildSessions`, which
`runtime` implements.

```text
crate          rank  module          holds
meka            0    main            argument parsing; picks a host or a cli handler
                1    oneshot         the host it holds: the one-shot run
                1    cli             clap definitions and one handler file per subcommand group
meka-http       1    http            meka serve: one runtime for the process, the router over it, the feeds and the webhooks
meka-acp        1    acp             meka acp: one runtime for the process, the editor's requests sent to it, what the editor is told of each session
meka-tui        1    tui             the screen: its transcript, how each item is drawn, its panels, the task that owns the terminal
meka-host       1    host            what the hosts share: the --skill block, the signals that end a server or a turn, the slash commands, whether an upstream's words reach a caller
                2    relay           tracing output routed to the screen, or to stderr
                3    render          the screen's rows and markdown layout, the approval block, status lines, the one-shot's answer, how a background task, a schedule and a session's export are shown
meka-runtime    4    runtime         the layer that owns sessions: a session's task, its handle and its observers, its events and their publisher, history read back as events, the child sessions agent_spawn and agent_followup ask for, the prompts a session's work asks and the files an editor serves it
                5    installation    the doors that edit config.toml and the credential rows: accounts, profiles, MCP servers
                6    view            the JSON record shapes --format json and the HTTP API share
                9    scheduler       the sweep that claims due schedules, runs their gates and queues their fires
meka-agent      5    agent           the turn loop, tool dispatch, compaction, recovery
                7    prompt          the system prompt and the per-turn context block
meka-tools      6    tools           the Tool trait, the registry, the built-ins, MCP tools as Tools
                8    session         the materials a session is built from, and its live cells
                9    background      tool calls the agent starts and does not wait for
meka-mcp       10    mcp             the MCP client: connections, published tools, progress, auth
meka-provider  11    provider        the Provider trait, wire types, the registry, one backend per API
meka-store     12    store           every SQL statement, behind one connection owner
meka-base      13    ports           the engine's three ports, their events and questions, and Unattended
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

`relay` is installed by `main.rs` as tracing's writer; the screen drains it, and every other run
writes it to stderr. `render` is reached only from `main`, the hosts and `cli`. `text` is the
lowest leaf so that `error` can render `MekaError::ProfileNotConfigured` through
`text::unknown_name`.

Put new code where its callers already are: a type read by `store` and `host` belongs in `store` or
below, never in `host`. A new module fails the test until it is given a rank.

| Module | Holds |
|--------|-------|
| `crates/meka/src/main.rs` | Dispatch only: parse arguments, pick a host or a CLI handler, map the exit code. |
| `crates/meka/build.rs` | The Windows icon resource, and `MEKA_GIT_REVISION`: the commit the binary was built from, `-dirty` included, which the screen's banner shows beside the version; absent outside a checkout unless the build's environment sets it. |
| `crates/meka/src/cli.rs`, `crates/meka/src/cli/` | The clap definitions and one handler file per subcommand group (`account`, `background`, `inbox`, `instructions`, `mcp`, `memory`, `profile`, `project`, `recall`, `schedule`, `session`, `skills`, `tool`): everything that owns the stdout/stderr contract. `account`'s edits, `profile` and `mcp` are the prompts, flags and listings over the doors in `crates/meka-runtime/src/installation/`, on the store `main` opens; `instructions` works on the file alone; every other group, and `account`'s listing and reads, runs on a `Runtime::for_commands` that `main` makes for the command over that store (`with_commands_runtime`). |
| `crates/meka-runtime/src/installation.rs`, `crates/meka-runtime/src/installation/` | The installation's doors, which the CLI calls and `Runtime::apply` runs: `account.rs` writes `[accounts.<name>]` under the config file lock and holds the browser login that acquires a credential; `profile.rs` writes `[profiles.<name>]` and takes a `ProfileChanges`; `mcp.rs` writes a `[[mcp.servers]]` entry, takes a `ServerChanges`, stores a server's secrets and runs its OAuth login behind a `LoginPrompt`. `Patch<T>` is the one tri-state every edit is spelled in: a key kept, removed or set. `instructions_target` says where a write of the standing instructions lands, and `write_instructions_file` writes or removes it. No prompt and no request body reaches it. |
| `crates/meka-host/src/host.rs`, `crates/meka-host/src/` | What the hosts share: `wait_for_shutdown_signal`, `relay_provider_errors`, `build_skill_invocation` (the `--skill` block a run opens on), and `COMMANDS`, the slash-command table the screen offers and ACP advertises, beside the word shapes the two read alike (`CommandWords`). `terminal.rs` is the Ctrl+C ladder (`Ladder`, and `Hearing`, which sends each stop at once and reads its answer as it comes, so no press or bound waits on a session stuck in a call) and the `Interruptions` the screen and the one-shot hear presses and signals from. `render` and `relay` sit beside the root. |
| `crates/meka/src/oneshot.rs` | The one-shot, the host the binary holds: one `Runtime` with what a one-shot is (`Serves::Nothing`, `one_shot`), one turn on the session it creates or opens, printed from the events, and the runtime shut down; `meka session compact` runs here too. |
| `crates/meka-tui/src/tui.rs`, `crates/meka-tui/src/` | The screen: `held.rs` is the session it holds on the runtime, `model.rs` the transcript it draws from, `view.rs` how each item is drawn and the viewport, `panel.rs` the panel a command's answer, a picker or the approval prompt opens in, `screen.rs` the task that owns the terminal. |
| `crates/meka-acp/src/acp.rs`, `crates/meka-acp/src/` | `meka acp`: one `Runtime` for the process, the editor's requests sent to it as commands (`requests.rs`), each session the editor has open read by a task of its own (`sessions.rs`), what the editor is told of a session drawn from the runtime's events and stored rows (`updates.rs`, over `cards.rs`, `messages.rs` and `options.rs`), and the prompts and file calls relayed to the editor (`asks.rs`). |
| `crates/meka-http/src/http.rs`, `crates/meka-http/src/` | `meka serve`: one `Runtime` for the process and the router over it (`http.rs`), each route in the file of its concern with its request and response shapes (`sessions.rs`, `conversation.rs`, `messages.rs`, `turn.rs`, `inbox.rs`, `responses.rs`, `schedules.rs`, `stores.rs`, `installation.rs`, `info.rs`), `feed.rs` the session feed and the server feed, `webhook.rs` the webhooks' delivery and what is delivered, and `frames.rs` the translation of the runtime's events into what a client is sent: a reader's frames and how it joins a turn, a held turn's answer, the server feed's frames and the webhooks' deliveries. |
| `crates/meka-runtime/src/runtime.rs`, `crates/meka-runtime/src/` | The layer that owns sessions; most owners of "Who owns what" live here. Beside them: `observer.rs`, what an observer says of itself and the `Subscription` it is handed; `history.rs`, a session's rows read back as the `Recorded` values its events carry; `children.rs`, what building a worker takes (`build_worker`); `assembly.rs`, what the sessions of a process share (`Assembly`, `SharedDeps`) and how a session's agent is built (`build_session_agent`); `doors.rs`, what the process serves as the `Runtime` hands it out (`Installation`, `Mcp`, `Memories`, `Skills`, `Accounts`, `Recall`, `Runtime::builtin_tools`); `arrivals.rs`, the session's side of the engine's `Arrivals`. |
| `crates/meka-agent/src/agent.rs`, `crates/meka-agent/src/` | The `Agent` and its options, and the ports it is built with: `journal.rs` is the `Journal` every write to a session's rows goes through (`StoreJournal` writes straight onto the store), `arrivals.rs` is `Arrivals`, what a running turn learns has arrived, and `runs.rs` is `Runs`, which a call that detaches takes its slot from and hands its `Run` to. `turn.rs` runs a turn in phases (`open_turn`, `run_rounds`, `settle_turn`) and owns `TurnInput`; `dispatch.rs` executes tool calls through `run_admitted_call`; `ledger.rs` keeps a turn's `TurnLedger`; `compaction.rs` summarizes; `recovery.rs` decides what a failed request becomes; `fallback.rs` moves a turn to the next profile of its chain. |
| `crates/meka-runtime/src/view.rs` | The record shapes `--format json` prints and the HTTP API serves, each defined once with its `From` conversion from the store or config type it shows: `SessionView`, `ProfileView`, `ProjectView`, `AccountView`, `McpServerView`, `McpToolView`, `ScheduleView`, `GateView`, `MemoryDetail`, `ToolView`, `SkillView`, `SkillDetail`. A host adds what only it can answer around the shared core by `#[serde(flatten)]`: the HTTP `SessionResponse` flattens `SessionView`; `InstalledSkillView` and `ConfiguredToolView`, which the CLI prints, flatten a core under what only a terminal should see, such as a path on this machine. Every `Option` field is omitted when absent, never `null`. |
| `crates/meka-tools/src/session.rs` | What a session is made of: `CoreMaterials` and `SessionMaterials` (what every agent and registry of a session is built from), `SessionCells` (the level, the directory and roots, the read boundary and the network, the session id, the project, the checklist, the published profile, the context gauge, the session's `Events`, `Asks` and `Files`, the session lock slot, a pending compaction), `ToolSite` (the cells a built-in reads), `AgentOptions` and `CompactRequest`. No host and no SQL. |
| `crates/meka-provider/src/provider.rs`, `crates/meka-provider/src/` | The `Provider` trait, the wire types, `MessageAccumulator`, the registry of profiles, and one backend per API: `anthropic/messages.rs` and `anthropic/subscription.rs` over `anthropic/shared.rs`; `openai/chat_completions.rs`, `openai/responses.rs` and `openai/subscription.rs`, the last two over `openai/responses_wire.rs`; `google/interactions.rs` over `google/interactions_wire.rs`, and `google/subscription.rs` (with its `transport.rs` and `envelope.rs`) over `google/generate_content_wire.rs`. Every streaming backend reads SSE through `sse.rs`; the refresh-once rule for a rejected subscription credential is `provider::credential::send_with_one_refresh`, beside `SubscriptionCredential`, the one token-refresh-and-rejection machine every subscription backend runs; `mock.rs` is the scripted provider the test suites drive. |
| `crates/meka-tools/src/tools.rs`, `crates/meka-tools/src/` | The `Tool` trait, `ToolContext`, `admit_arguments`, the registry and its builders, the gate toolset, the built-in tools, and `mcp_adapter.rs`: each remote MCP tool as a `Tool`, and the registry as a subscriber to the client's tool lists. A built-in reads the session it serves through one `ToolSite`. |
| `crates/meka-mcp/src/mcp.rs`, `crates/meka-mcp/src/` | The MCP client: `ServerEntry` per server, the connector and its reconnects, the client handler, `policy.rs` (which of a server's tools register, load eagerly, and at what level, as pure config policy), `subscriptions.rs` (what the model subscribed to, applied to every connection the entry adopts: per-URI requests on a 2025-11-25 connection, one `subscriptions/listen` stream on a 2026-07-28 one), each server's tools published to whoever subscribes (held weakly, so a session that is dropped takes its registry with it), progress and resource-update routing on `McpClientContext`, and auth. It never names a registry and never talks to a terminal: an interactive login goes through the `oauth::LoginPrompt` installed on the client context, which only a login run with a person at hand provides. |
| `crates/meka-store/src/store.rs`, `crates/meka-store/src/` | The store. `migrations.rs` is the append-only ledger; `locks.rs` the per-session file claim; `backup.rs` the copy taken before a migration; `export.rs` the archive format; `projects.rs` the `projects` table and the one transaction a rename or a removal is; `credentials.rs` the credential rows and the wait for another process's token refresh; `connection.rs` the store's SQLite connection, on a thread of its own that runs each closure handed to it in order; every other file owns the statements for one table family. |
| `crates/meka-base/src/schedule.rs`, `crates/meka-base/src/schedule/` | Schedules as a domain: timing, gates, and `SchedulerMemory` (`schedule/memory.rs`), the per-process record of which refusals have been reported and of which gate probes keep failing. No SQL. `crates/meka-runtime/src/scheduler.rs`, above the store, is the sweep that fires them. |
| `crates/meka-base/src/turn.rs`, `crates/meka-base/src/inbox.rs`, `crates/meka-base/src/task.rs` | The records the store keeps, defined below it so that every layer may hold one: `TurnRecord` with `TurnSource`, `TurnEnding` and `CancelReason`; `InboxItem` with `InboxOrigin`, `Fire` and `InboxState`; `BackgroundTask` with `TaskStatus`. The store's files of the same tables hold what reads and writes the rows. |
| `crates/meka-base/src/config.rs`, `crates/meka-base/src/config/` | `ConfigFile`, loading, `expand_env_vars` (the one `${VAR}` grammar), `ResolvedConfig`, and the vocabulary every layer reads; `mcp.rs` and `serve.rs` hold the `[mcp]` and `[serve]` schemas. `profile.rs` is `Backend`, an account and a profile as written, a profile as resolved through its account, `select_profile` and `require_profile`. Live services and probes are resolved above it, not here. |
| `crates/meka-agent/src/prompt.rs`, `crates/meka-agent/src/prompt/world.rs` | The system prompt and `build_turn_context`, the block the model sees ahead of every user turn; `world.rs` renders the world state, whole or as the diff against what the model was last shown. |
| `crates/meka-base/src/fs.rs`, `crates/meka-base/src/oauth.rs`, `crates/meka-base/src/sync.rs`, `crates/meka-base/src/text.rs` | Private directories and the file locks; PKCE, the refresh timeout and the loopback callback; the one place a poisoned lock is recovered; and every pure text rule the surfaces share. |
| `crates/meka-base/src/clock.rs` | `Clock`, the current time as a value: every host runs on the system's, the store holds it and hands it to each handle it builds, and whatever decides or records by the time reads the store's (`store.clock().now()`), so one clock stamps a row and judges it. A test hands the store a clock that follows tokio's, and then pausing and advancing tokio's clock moves stamps, due times and timers together; such a store waits for its connection's thread on a blocking task, which a paused clock counts as work, so the clock does not jump to its next timer while the store answers. |

## One turn

The session's task admits the turn, the agent runs it on a task of its own, and what the user sees
comes back through the session's sink, the engine's `Events`.

1. **Input.** A host builds a `TurnInput`: `TurnInput::words` for typed words, `TurnInput::sent` for
   blocks, each with its images, and `MekaError::EmptyPrompt` for one that says nothing. It sends it
   in a `NewTurn` with `if_unanswered`, what becomes of the prompt when the turn produces nothing:
   the HTTP turn takes it from the request, and every other host keeps the prompt. A turn the
   session opens on inbox items withdraws its opening message instead (`PromptRetention::Withdraw`).
2. **Admission.** `Session::admit`, on every host: the session idle, then a slot of the process's
   turns, then its profile and project resolved from its row (`resolve_at_admission`). The engine's
   own checks follow as the turn's task begins (`Agent::admit_turn`): the required MCP servers, and
   whether the serving profile reads every image the request would carry.
3. **The loop.** `Agent::run_turn` appends one user message of two blocks: a `TurnContext` block
   holding everything Meka injected (permission and execution context, world state, budget,
   background outcomes, the resume notice) and a `Text` block holding the words as typed. It then
   sends a `CompletionRequest` and dispatches every tool call the response carries through
   `Agent::run_admitted_call`, a `tool_call` as the call it names and a call of a deferred tool
   only once the tool is loaded (`ToolRegistry::call_runs_as`), replaced or refused ahead of the
   catch and the lookup so every door is the named tool's: `admit_arguments` type-checks the
   arguments and takes out
   `background`, the flag that detaches a call, which a tool takes only when it has a start step
   (`Tool::as_detachable`); `start_background_call` records the task, runs that step inline and
   hands the run to the session's `Runs`; `admit_tool_call` decides run, ask or refuse. Each call
   gets a `ToolContext`: the session id, the tool-use id, the prompt id, the session's `Events`,
   `Asks` and `Files`, and the cancellation token. Every request carries the conversation whole; the
   context ceiling and compaction are its only bound. Workers receive permitted server instructions
   and granted memories here; their system prompts carry the role and granted standing instructions,
   without repeating active tool descriptions. Skill updates use the same bounded renderer as the
   initial skill index.
4. **Recovery.** A failed request goes through `TurnRecovery`: a retry, a degraded resend or a
   reported failure. A rejection that `MekaError::rejects_thinking_signature` names is answered
   first, by a resend with `Message::without_claude_thinking` applied, recorded as an
   `Event::Unsign`. Once a profile's retries are spent on an error that says it cannot serve
   (`MekaError::is_profile_unavailable`), `agent::fallback` opens its breaker in the
   `ProviderRegistry` and binds the next profile in its chain the turn has not tried; the turn's end
   restores the named profile, and its row records the one that served. Compaction runs when the
   context gauge says so, when the model asks through `context_compact`, or when the user asks; a
   summary has the sections of `SUMMARY_SHAPE`, the messages received in the summarized turns are
   copied into it by code (the newest that fit `compaction_retained_budget`), and the world snapshot
   advances only after the replacement is saved.
5. **Output.** What the turn does reaches the user through the session's `Events`, `Asks` and
   `Files`, which the runtime implements once for every host (its `Sink` and its `Asking`); a
   sub-agent's questions are its root's prompts naming it, worded at their head by `approval_asker`.

## Where state lives

Non-secret settings live in `config.toml`. Secrets live in the store. Environment variables are
operational only. The store is one SQLite file, `meka.db` under `MEKA_DATA_DIR`, opened by `Store`,
and its shape is whatever the migration ledger says it is: a current store's `PRAGMA user_version`
is the number of entries in the ledger, and `HEAD_SCHEMA_FINGERPRINT` in `crates/meka-store/src/migrations.rs` pins the
columns of the tables in `HEAD_TABLES`; a migration that rolls back removes the copy taken before it, since the store is still what that copy holds. The count is the ledger's to state: `the_ledger_is_append_only` digests every entry, so read the ledger rather than this sentence for what the last ones do. What a row or an archive holds as JSON is read only in the shape this build writes: one test per stored type, through `conversation::testing::keys_a_decode_fills_in`, fails on a key a decode fills in, so a shape another version wrote is the ledger's to convert, or `bring_archive_forward`'s for an archive, never a reader's to tolerate. The entries after `messages_are_indexed_by_kind` give sessions a title, a pin and a search index, fold every diacritic in the search indexes, and number turns. Before them, `sessions_have_an_inbox` adds the inbox table and `messages_are_indexed_by_kind` indexes a session's rows by kind so a resume finds its last `compact_boundary` row and the context block counts them without reading the whole log; before those, `names_follow_the_vocabulary` gives every table, column and index the name the vocabulary uses and drops the `provider_credentials` view and a column nothing read. That view existed for one replay: the frozen `sessions_name_their_provider` reads the name when no default profile resolves, so `classify_by_shape` classifies a store that lost its `user_version` and has no such view at the version this entry leaves it, past that step, rather than at the baseline. Before it, `sessions_record_their_context_tokens` adds the occupancy a resume checks its first turn against, `background_tasks_spell_canceled_with_one_l` rewrites a task status an earlier Meka stored as `cancelled`, and `root_rows_take_the_default_level_once_the_config_reads` stamps `[permissions].default` on a root row that still records no level and refuses to migrate while `config.toml` cannot be read.

| Table | Owner | Columns and indexes |
|-------|-------|---------------------|
| `sessions` | `crates/meka-store/src/sessions.rs` | `id`, `created_at`, `updated_at`, `parent_session_id`, `working_directory`, `permission`, `approvals`, `profile`, `capabilities_json`, `token_id`, `additional_workspace_directories_json`, `subagent_spec_json`, `context_tokens`, `title`, `pinned_at`, `project` (the project the session opens on, empty for none), `incomplete` (set while a fork or an import copies its rows behind the row, which `whole_session_sql` reads), the eight cumulative counters `turns`, `input_tokens`, `output_tokens`, `cache_creation_input_tokens`, `cache_read_input_tokens`, `redactions`, `redacted_images`, `redacted_bytes`, the position of the last turn opened, `prompt_index` and `turn_index`, both NULL on a session that numbers nothing, and `tools_used`, the tools the session and its sub-agents have called as a JSON array, first call first, which the root writes with the counters. `idx_sessions_updated_at`, `idx_sessions_parent_session_id`. |
| `messages` | `crates/meka-store/src/sessions.rs` | `id`, `session_id`, `kind`, `content`, `created_at`, `turn_id`, `copy_of`, `said_turn_id`, `said_at`, `reply` (a reply's `ReplyRecord` as JSON, a kept copy's its original's; `NULL` on any other row and on a reply nothing was recorded of), `provider_fields` (an appended message's own fields as JSON, beside the blocks `content` holds). `idx_messages_session_id`, `idx_messages_session_id_kind`, and the partial `idx_messages_copies` (`copy_of`) and `idx_messages_said_turns` (a session's rows that carry `said_turn_id`). The writer names the turn; the store never infers one from the table. |
| `turns` | `crates/meka-store/src/turns.rs` | `id`, `session_id`, `source`, `started_at`, `ended_at`, `status`, `stop_reason`, `error_type` (the kind's name, never a URI), `detail` (Meka's sentence) or `refusal` (a refusal each surface words, as JSON), `cancel_reason` (why a canceled turn was), `profile` (the profile that served it), `permission` (the level it ran at), the four usage counters. `idx_turns_session_started_at`, which the listing's per-row `last_turn` subquery leans on: a second per-row join would be the one to measure. |
| `account_credentials` | `crates/meka-store/src/credentials.rs` | `account`, `credentials_json`, `updated_at`. |
| `mcp_credentials` | `crates/meka-store/src/credentials.rs` | `server`, `kind`, `secret`, `endpoint` (the endpoint the secret was stored for), `updated_at`; keyed by `(server, kind)`, so a client secret and its refreshable bundle coexist. |
| `mcp_credential_generations` | `crates/meka-store/src/credentials.rs` | `server`, `generation`: how many writes changed the server's credentials, counted in the write's transaction, so a host serving the installation can tell a server whose credential changed under it. |
| `blobs`, `message_blobs` | `crates/meka-store/src/blobs.rs` | `hash`, `media_type`, `bytes`, `size_bytes`, `created_at`; and `message_id`, `hash` for which message rows reference a blob. `idx_message_blobs_hash`. |
| `scratchpad_entries` | `crates/meka-store/src/scratchpad.rs` | `session_id`, `name`, `content`, `created_at`. |
| `schedules` | `crates/meka-store/src/schedule.rs` | `id`, `session_id`, `kind`, `spec`, `prompt`, `gate_kind`, `gate_spec_json`, `gate_last_output`, `gate_permission`, `claimed_by`, `claim_expires_at`, `attempts`, `created_at`, `last_fired_at`, `next_fire_at`, `timezone`. `idx_schedules_next_fire_at`, `idx_schedules_session_id`. |
| `inbox_items` | `crates/meka-store/src/inbox.rs` | `id`, `session_id`, `class`, `source`, `body`, `token_id` and `idempotency_key` (a replayed submission's scope), `created_at`, `not_before` and `attempts` (the retry), `appended_at`, `delivered_at`, `withdrawn_at`, `failure`, `last_error`, and a schedule's fire: `schedule_id`, `gate_output`, `occurrences`, `due_at`, `fired_at`. `idx_inbox_items_session_token_idempotency_key` (unique), `idx_inbox_items_session_delivered_at`, `idx_inbox_items_schedule_id`. |
| `background_tasks` | `crates/meka-store/src/background.rs` | `id`, `session_id`, `tool`, `label`, `status`, `outcome`, `scratchpad_entry`, `started_at`, `finished_at`, `announced_at`, `delivered_at`, `subagent_id`. `idx_background_tasks_session_id_status`. |
| `memories`, `memories_fts` | `crates/meka-store/src/memory.rs` | `id`, `name`, `project` (its tier, empty for the global one), `description`, `tags`, `body`, `priority`, `load`, `reference_list`, `source`, `created_at`, `updated_at`, `verified_at`, `expires_at`, `read_count`. `idx_memories_priority_created_at`. The FTS index and its triggers are rebuilt to this build's definition by `reconcile_index` on every open, so they are outside the ledger's fingerprint. |
| `recall_entries` | `crates/meka-store/src/recall.rs` | The screen's recall: `id`, `command_line`, `created_at`. |
| `projects` | `crates/meka-store/src/projects.rs` | `name`, `created_at`. |
| `messages_fts` | `crates/meka-store/src/search.rs` | The session search index over the words people said, keyed by `messages.id`, written with each row, its entry dropped with the row by a delete trigger; `search::reconcile_index` brings it to this build's definition on every open, so it is outside the ledger's fingerprint. |

Per-process state that is not a table has an owner too: the scheduler's memory of which refusals it
has already reported, and of which gate probes keep failing, is the `SchedulerMemory` on the
`Store`; MCP progress routing and resource updates live on the `McpClientContext`; the per-path
write locks are the `WriteLocks` on the runtime's `Assembly`, cloned into every session's
`CoreMaterials`; a session's sticky approval answers are its `Prompts`' (`StickyApprovals`), in
memory and never persisted.

## The doors

Most defects that survive review are one rule enforced at one entry point and forgotten at a
sibling. Each rule below is written once, as the predicate its row names. Where the predicate sits
in an owner every path reaches the same way, the Doors cell says so in a few words; where several
entry points must each call it, the cell lists them, and a new path calls the predicate rather than
restating the rule. What "Who owns what" decides is not repeated here.

| Rule | Predicate | Doors |
|------|-----------|-------|
| Whether a memory write may grow the inline tier | `store::memory::inline_budget_refusal`, judged after the statement inside the immediate transaction of `MemoryStore::write` and `write_body`, against `[memory] inline_max_bytes`; `WorldSnapshot::with_inline_max_bytes` lays the band out by the same measure | every write, through `MemoryStore::write` and `write_body` |
| Whether a session row is whole | `store::whole_session_sql`, false while a fork or an import copies its rows in short transactions behind the row; `Store::delete_unfinished_copies`, through the startup sweep, takes one a crash left | the listing, session search (through `SessionReach::sql_term`), `last_session_id`, `find_sessions_by_prefix` and `all_session_ids`, the session counts of a project and a profile, and the turn sweep; a reader that names an id needs none, since a copy's id is its copier's until whole; the profile rename guard counts an unfinished copy, which runs on its row once whole; the deleting doors take every row |
| Which rows history shows | `messages.copy_of`, the row a copy a compaction kept copies: written by `Store::save_compaction` (`link_kept_copies`, which matches each kept message to the message of the view the compaction replaces that holds it, each the row it is shown as, so one the view rewrote in place pairs with the row it was said in and a turn two compactions kept is a copy of a copy, and a reader follows the chain to the row it stands for: `Store::original_positions` for the context, `taken_rows` for a rewind), carried by a fork and an archive (as a position), and cleared by `search::release_copies_of` when the turn sweep takes that row, which also indexes the copy's words; beside it `messages.said_turn_id` and `said_at` (`SaidStamp`), the turn that said a kept message and when, which every copy carries from the row it pairs with and keeps once it stands alone, so the history, the context, a rewind or a branch by turn and a turn's `messages` name that turn and time, while the row's own `turn_id` and `created_at`, the turn that wrote the copy, date it for the turn sweep and mark turn ends on the screen; `RowRange::History` (`Store::load_history`), the log pages and the search index's `indexed_words` leave a linked row out | the screen's and ACP's replays, `conversation_search`, `conversation_read`, the Markdown export, session search; the view, a rewind, a fork and the archive read every row |
| What forgets the conversation's old shape when the log is rewritten | `Agent::reset_conversation_markers`: the accepted-prefix marker, the world snapshot, the read tracker, the schema advisories, the response a compaction armed for `cc_prev_msg` (a compaction takes it first and carries it forward), the gauge and its row, and the previous request and message ids when no assistant message is left | compaction, a rewind of a resident session (`crates/meka-runtime/src/edits.rs`, for every host), a reload of what the store holds (`Agent::match_the_store`), a session reading its conversation again after a flight's task died (`crates/meka-runtime/src/session.rs`); a prompt a turn takes back shortens the view alone, and brings only the accepted-prefix marker within it (`Agent::keep_accepted_within`, at the end of `settle_prompt`) |
| Whether a count taken on one view of the conversation cuts the other in the same place | `Agent::match_the_store`, which replaces a resident conversation with the store's when the two hold different numbers of messages; `Agent::match_the_store_after_a_failed_save` asks only once a write failed (`Agent::note_save`, which every save helper of the agent passes through, sets `store_behind`), and a reload records where the store's view first differs from what memory had sent (`unaccepted_from`), the furthest back a turn's degrade then reaches until a request is accepted; a withdrawal whose save fails is undone in memory | a rewind of a resident session through `Agent::rewind_resident` (`crates/meka-runtime/src/edits.rs`, for every host); after a failed save, the start of every turn and a compaction |
| Which tools a session has called | `Agent::note_tool_called`, into `SessionStats::record_tools_used`: a call counts once it reaches its tool, run there or refused by its level or for a step it skipped (`ToolRegistry::call_runs_as`), and a session's set is shared by its sub-agents with the counters, saved on the root's row with them, and read back on a resume | `Agent::run_admitted_call` (inline dispatch and the checkpoint's own calls, not the summary it submits) and the door's refusal in `Agent::resolve_and_execute_tool`; `Agent::note_tools_called`, the same rule over the context's calls, each counted as the tool it reached (`ToolRegistry::call_stood_for`), at a turn's start and in `reset_conversation_markers`, as Claude Code reads its transcript; copied by a fork and an archive |
| Whether a session is a sub-agent's | `store::spawned_session_sql` in SQL; `SpawnTerms::describe` for the sentence every refusal starts with | every listing, session search and the inbox's queries; in the runtime, an opening (`Runtime::session_with`), a session's build and an item left for a dormant session (`refuse_a_spawned_session`), a change of a setting but a label (`check_change`), a schedule (`Schedules::create`); HTTP's feed, `POST /responses` and fork through `Catalog::spawn_terms`, and its `PATCH` through `check_change`; ACP's refusals (`crates/meka-acp/src/params.rs`) |
| What the retention sweep may take | `EXPIRABLE`: a root by its own age, spared while a pin, a schedule or an open inbox item (neither delivered nor withdrawn) sits anywhere in its tree | the retention sweep, `meka session remove --older-than-days`, and `[serve].delete_on_idle` (`Store::delete_session_if_expirable`, which asks it without the age) |
| How old a message row is, and which rows a turn sweep may take | `ROW_AGE_SQL` in `crates/meka-store/src/sessions.rs` (its turn's end, else its turn's start, else its own stamp), and only below the session's latest `compact_boundary` row; a copy of a row it takes becomes the row history shows, and a turn's record stays while a row of it stands, on either side of the boundary, or a copy says it | `Store::delete_expired_turns` at startup, hourly and at each turn's start, each sweep telling the sessions it took rows from (`TurnSweep::sessions`) as `HistoryChanged` with `Swept`: a turn's own through its sink, the store-wide ones each session resident here through its task (`SessionHandle::swept`); `view_holds_a_turn_older_than`, which decides whether a retention compaction has to run first |
| What a delete locks | `Store::lock_tree`: the session and every sub-agent under it, since the cascade takes them; `Store::lock_sub_agents`, the sub-agents alone, for an owner that holds the session's own lock: a resident session's delete asks it where it is admitted, ahead of its release, leaving out its sub-agents at work, and deletes under those guards (`Store::delete_session_holding`), which asks for the ones left out | the store's deletes of a session nobody holds, which every delete reaches through the catalog (`Catalog::delete`, `delete_each`, `delete_all`, `delete_unused_for`) and the retention sweep; the owner's deletes (`Store::delete_session`, `delete_session_if_expirable`), which a resident session's delete and its deletion for idleness reach (`crates/meka-runtime/src/session.rs`) |
| What `${VAR}` means in `config.toml` | `config::expand_env_vars`, one grammar (`${VAR}`, `${VAR:-default}`; an unclosed `${`, an empty name or a nested default is reported as malformed and left as written); what a miss or a malformed reference costs is the caller's: `[serve]` refuses, an MCP server is refused when it sits in `args`, `env`, `url` or `headers`, and `mcp add` skips its probe | `[serve]` tokens and URLs, every MCP server field |
| What a tool call's arguments are, and whether it detaches | `tools::admit_arguments` | dispatch, ahead of every tool |
| What the dispatch door makes of a call | `ToolRegistry::call_runs_as`, handed the deferred tools the model has loaded: the call it reaches a tool as, and the refusal the door answers with in place of running it; one refusal says everything the call has to do. The first half is `ToolRegistry::call_stood_for`: the call a `tool_call` names (`load_tool::named_call`, the one reading of the tool and the arguments it carries), unless the registry holds no `tool_call`, its wire rejects the name, or the tool named is active, which `tool_call` then refuses. The second is the rule for a tool deferred to the model (`Carried::steps_skipped`): it is called only after it is loaded (its name among the loaded ones, else the refusal names the tool the model loads it with), and through `tool_call` where the delivery calls a loaded tool through that and the model is shown it. A `tool_call` the door would run is refused too for any key beside `name` and `arguments` (`load_tool::misplaced_key_refusal`), and a call made in another delivery's form with what the profile uses in its place: a `tool_load` where the wire's own search item loads and a `tool_call` no request carries, whatever it holds (`load_tool::not_shown_refusal`, the one wording, which `tool_load` gives a load of such a tool too; for a `tool_call`, its name read even when `arguments` arrived as a string, the tool to call by its own name and the load that tool still needs), and a `tool_search` that names tools where only its query is read (`load_tool::misplaced_names_refusal`). A call that reaches no tool, a withheld one's among them, is refused nothing here and answered by the lookup, `ToolRegistry::find`; what is said of its server is `RegistryView::server_reason`'s, which `tool_load` asks too: nothing of a name the scope does not admit, and the same of a withheld tool as of a name no tool has | the dispatch door (`Agent::resolve_and_execute_tool`, ahead of the catch and the lookup, so the level, the approval, the background hand-off, the schema advisory and a panic's report are the named tool's; a refused call is counted as a call of the tool it reached and nothing else of it happens) asks `call_runs_as`. `Agent::note_tools_called` asks `call_stood_for`: a conversation read back cannot know what was loaded when a call was made, so a call counts as the tool it reached whether it ran or was refused there. The scratchpad's settlement of a round (`build_tool_use_map`), which holds no registry, asks `named_call`, since a refusal settles inline under either name. The checklist's replay and the scan for `tool_load` calls are keyed on tools that are never deferred and ask neither, which holds because `tool_call` refuses a tool that is not deferred. The record and every surface keep the call as the model sent it |
| Which deferred tools count as loaded | `load_tool::loaded_tool_names`, handed the conversation, by the delivery. Under one that appends, `load_tool::loaded_in_the_log`: every successful load the log holds and the snapshot a compaction boundary carries, since the array declares the tool and may only grow. Under any other, what the view the model is sent (`Conversation::as_slice`) shows in the form the delivery reads: a result that did not fail holding references the wire turns into definitions (`DeferredToolDelivery::references_expanded`: a result of references alone on Anthropic's wires, a result of the search item on a wire with one, which is what each of those encoders sends) or, where the text a load answers with is the schema, a `tool_load` result whose text still stands, for the names its call asked for. So a load the summary of a compaction replaced is forgotten and one in the rounds kept verbatim counts, a repair forgets the loads of what it took out (a rewind, a degraded exchange, a stripped reference), and a load recorded in another delivery's form shows nothing. Decided by the kinds of the items a result holds, the call that asked and whether it failed, never by its words. Where a loaded tool does not join the array a batch loads whole or fails, so such a batch records no name it did not show. Read under `indirect`, two loads count whose text shows no schema: one of a tool that was active then and is deferred since, which was told it is in the catalog already, and one of a name an `append` batch could not resolve, registered since. `tool_load` and `tool_search` keep their results inline under every delivery (`Tool::keeps_result_inline`), since a load's answer is the schema and a search's is the load where a load is answered by reference, and a load's text stays out of the large-output pass where it is all that shows the schema (`SpillHint::shown_whole`) | `Agent::request_tools` for each request, and again under the fallback's delivery when one starts serving: the `RequestTools` that served comes back with the reply (`Agent::run_streaming`, `Agent::complete_with_retry`), and the round's calls are held to its loads. A compaction records `loaded_in_the_log` in its boundary whatever wire serves |
| What a delivery of deferred tools means to a site | one method of `DeferredToolDelivery` per question: `appends_loaded`, `loads_by_reference`, `takes_deferred_tools`, `prices_loaded_schemas`, `loads_by_search`, `is_search_item`, `loads_with` (how a model that holds some tools loads one, a `Loader`), `loads_as_text_alone`, `references_expanded`, `calls_indirectly` | `ToolRegistry::active_tools` and `tool_catalog`, `tool_load` and `tool_search`, `loaded_tool_names`, the discovery text (`prompt::deferred_tool_usage`), a search's note on a deferred match and the door's refusal of an unloaded call; the two wires with a search item of their own ask `is_search_item` which tool is the item, and `references_expanded` what a result declares, as Anthropic's asks `holds_references_alone`, the test that method makes for it; each backend maps the profile's `deferred_tools` through `DeferredToolDelivery::of`, and only a wire building its own encoding names a variant |
| Which tools the model is shown under a delivery | `load_tool::is_shown_under`: every tool but a discovery tool the delivery has no use for, which is `tool_load` where the wire's own search item loads and `tool_call` wherever a loaded tool is called by its own name. `Carried::rides` adds that a discovery tool is there only while something is deferred to the model. `tool_search` is shown under every delivery, as the live one declares it (`Carried::definition`): Meka's function, or described and shaped as the endpoint's search item, which such a wire renders in its protocol's slot and declares only where it is handed the tool | the request (`ToolRegistry::active_tools`) and the catalog the model reads (`ToolRegistry::tool_catalog`: the context block, through `WorldSnapshot::new`, and a host's listing of what a session can call), by `rides`; a load and a call of `tool_load`, by `is_shown_under` alone, since one with nothing deferred still says what became of the tool asked for. `ToolRegistry::registered_catalog`, for `meka tool`, lists every registered tool instead |
| What becomes of a tool the registry defers | `Carried::of`: deferred to the model where it holds a tool that loads one (`DeferredToolDelivery::loads_with`); else declared outright, an active tool, where the scope's allow-list names it (`ToolScope::names_tool`), and withheld where it does not. It asks neither the level nor the approvals switch, since a change of either must not rewrite the cached prefix the array heads | every door that shows, finds, loads or runs a tool for the model, through `RegistryView::carried` |
| What a sub-agent is given of its parent's tools | `RegistryHandle::gives`: the servers' listings the parent's registry holds (`ServerListings`), which the sub-agent's registry is built from and never from the MCP manager's (`install_on_worker_registry`), so it holds no server's tool its parent does not, and none at another level; and the scope, judged in the same read by how the parent comes by a deferred tool at its level (`Loading`). Unasked, it narrows the scope by nothing. By asking the person, it denies whichever would run unasked of `tool_load`, `tool_search` and the servers' tools and meta-tools the allow-list names beyond the parent's active ones (`named_beyond`), since what the parent reaches through the person the sub-agent must too. Where nothing loads, it denies all of them | `agent_spawn`, which records the denials with the terms; `combined_for_followup`, which asks again of the parent as it is then and records nothing; `build_worker`, which installs the listings |
| What a call or a load of a name finds | `Carried::find`: an active tool, a deferred one, one whose name the wire rejects (`Found::Rejected`), or nothing, which a withheld tool is as much as a name the registry does not hold. What a search and a hint for a mistyped name may answer with is `Carried::offered`, each active tool that rides and each deferred one | the dispatch door, the count of the tools called, `tool_load` and a gate `schedule_create` is asked for ask `find`; `tool_search`, a load's hint, the door's and a prompt that names a tool ask `offered` |
| What the model is told about loading and calling a deferred tool | `prompt::deferred_tool_usage`, from the catalog and the delivery: nothing with nothing deferred, and `tool_call` only where the catalog holds it | `WorldSnapshot::new`, which keeps the sentence in place of the delivery, so the full rendering and the diff read one sentence and a change of it is stated |
| Whether a profile may state `deferred_tools = "native"` | `DeferredTools::refusal_on`, by `Backend::loads_deferred_tools_natively`; `DeferredTools::resolve` holds it with the default of an unset key | `resolve_profile`, which load and every write door's reparse reach, and `profile add`'s flags ahead of its prompts |
| What a call's end is announced with | the settled result, so a surface is told what the conversation records: `Agent::announce_completions` for a round, once `save_explicit_scratchpad_results` and `persist_oversized_results` have run; the checkpoint's own `CheckpointCallCompleted`, once its save and `bound_checkpoint_result` have | a round (`run_tool_round`), a checkpoint's call (`run_checkpoint_turn`) |
| Where a call's output goes when the call names a `scratchpad` entry | `tools::scratchpad::redirect`: saved under the name with the reference left in the result, or refused for a name a parent lent | a round's calls and a checkpoint's, through `save_to_named_entry`; a background call's report, in `background_outcome`, whose entries, its images' and a spill's among them, `record_background_outcome` writes in the task's end, only while its row is running; never a result whose `ToolOutput::is_output` is unset, which `Agent::tool_result` leaves unset for a tool whose `Tool::keeps_result_inline` is true (the scratchpad's tools, the checklist's, `context_replace`, `tool_load` and `tool_search`) |
| What a blank or wrong-typed argument means | `crates/meka-tools/src/util.rs`: `require_str`, `optional_str`, their `_allowing_empty` forms and `string_or_list` (blank is "not given", a wrong type is refused by name, a blank list entry is dropped), with `text::deserialize_blank_as_none` for a serde-parsed tool; `crates/meka/tests/layering.rs` fails on a raw read outside its `RAW_ARGUMENT_READERS` ledger | every built-in's string and list arguments |
| Where a process is started, and what it is handed for memory | `process::spawn_tree` and `process::spawn_with_pre_exec` (and `process::prepare` with `process::adopt` where rmcp makes the spawn): the highest `oom_score_adj` on Linux, a job capped at the machine's memory on Windows; `crates/meka/tests/layering.rs` lists every spawn site in its `PROCESS_STARTERS` ledger | the shell tool, the screen's `!command`, schedule gates, stdio MCP servers and an HTTP server's `headers_helper`, the Bubblewrap smoke test, the confined Windows command |
| How a command is run, bounded and stopped | `process::run` over a `process::Tree` (a session of its own on Unix, the job on Windows; dropping it kills the tree): each stream drained under a `process::Keep` rule (a shared `OutputBudget` whose crossing ends the command, a head read to the pipe's end, or a tail with a count of what was let go), the tree killed on a stop, a timeout or a spent budget, and the drains collected within a drain timeout that keeps what they read, or at once on a stop | `shell_execute` (whose confined Windows command shares the drains), the screen's `!command`, a schedule gate's shell probe, an HTTP server's `headers_helper` |
| How a host that serves the installation writes it, and what it serves | `SharedDeps::write_installation`, the one sequence: under `installation_doors`, the file is parsed once and refused when it fails to parse, holds an MCP server entry the manager refuses, or holds anything else startup refuses (`SharedDeps::servable`, asked of every read in full, since what `[serve]` and `[web]` refuse turns on files `config.toml` only names); the edit decides on that parse and runs its door, which undoes what it wrote (its file write, and the secrets an MCP edit stored) when a later step fails, the file being served anyway when it moved; `serve_installation` then reads the file whole, holds it to everything startup holds a file to every time (`SharedDeps::servable`: `ResolvedConfig::validate`, the `[web]` client, and on `meka serve` the `[serve]` resolution, so an edit from outside landing between the door's write and this read is never served unchecked), replaces the catalog with the `[thinking]` budget and `[session].context_window` its profiles complete with, under the provider cache's lock so no build from the old catalog is cached after it (`ProviderRegistry::resolve`), resolves device ids, brings the manager to the file's entries (restarted when the connection differs, `installation::mcp::same_connection`, or when the store's count of the server's credential writes moved, `TokenStore::mcp_credential_generations`; reconfigured in place when the tool policy alone differs, `McpClientManager::reconfigure_server`), records the read for `config_changed` (at the file's time after a device id's write only when the file states nothing more than the read and the ids, `modified_through_device_ids`), and reads the instructions again, keeping the last text when they cannot be. A credential write counts only when it changes a row. A browser login obtains its credential outside it, the MCP flow against an in-memory store, and commits through it, refused when the account or the connection it began on changed (`account::commit_login`, `mcp::commit_login`); once its commit has begun, nothing that ends logins settles it. Every MCP credential row records the endpoint it was stored for, and a connect uses it for that endpoint alone (`mcp::auth::presentable`: OAuth tokens at their canonical resource URL, a bearer or a client secret on its origin; a client secret is then sent to the token endpoint the server's metadata names, or `/token` on its origin when it publishes none); a credential is never bound to a `url` the environment leaves unresolved (`installation::mcp::endpoint_of`); a revocation is read before a clear and before any secret the same edit stores, carries the client secret stored for the grant's own origin alone, and is sent once the clear commits, whatever a later step answers: a door's is kept as the door returns, ahead of the serving (`through_the_file`'s `Done`), and sent by `run_queued` whether or not the file is then served, and `purge_server` sends its own when the config write after its clear fails (`mcp::auth::Revocation`, `#[must_use]`). A profile rename repoints the live cells of every resident session and running sub-agent (`PublishedProfile::rename_profile`, `RunningSubagents::rename_profile`), refuses only what would run on another profile (`Store::sessions_run_on_profile_name`: a root on the name, a sub-agent pinned to it), and undoes exactly what it moved (`Store::undo_profile_move`). The typed refusals' HTTP wording lives in `ProblemDetail::for_error` alone. `PUT /v1/instructions` takes the same lock through `write_instructions` | every edit on a host that serves the file, through `Runtime::apply`; `POST /v1/config/reload`, the write with no edit |
| What a model returned, and what a provider said about it | recorded as returned, part for part: each object to the element that stands for it (the response to the `ReplyRecord`, a Chat Completions message to its `Message`, a part to its block), keeping what nothing else holds as `provider_fields` (`provider::fields_beyond`), a stream folded as its protocol's reference client folds it (`provider::accumulate_delta`, Claude's `message_delta` and `citations_delta`, a Claude block, a Responses item and an Interactions step in the place their `index` and `output_index` name through `StreamEvent::Place`, a Chat Completions message's calls after its words, an item's parts in their index order (`responses_wire::Parts`), the Responses terminal `response`), without what restates the request (`responses_wire::response_fields`), and what has no element as `Unrecognized`; `Thinking.parts`, `Refusal`; how it stopped in `Stop` (`StopReason`, the provider's `word`, its `details`) inside the `ReplyRecord` of the `messages.reply` column, with the model, the profile and the usage, carried by `store::RecordedEvent` through the save doors; a cut reply whole under `ReplyCut` (`turn::cut_reply_rows`) with a `Repair` for its unrun calls; a compaction's rounds as `RecordedMessage`s, a failed one as `Event::CompactionFailed`; a kept copy restored to its row (`link_kept_copies`) with a `Repair` restating the view; what a surface shows is decided where it is drawn (`reasoning_text`, `Message::holds_no_answer`, `Message::shown_content`, `refusal_words`), a live reply's parts one at a time as they arrive (`turn::DrawOrder`) | the turn loop, the nudges, compaction, every wire's decoder, the history, the archive, a fork |
| How someone else's text of more than one line sits inside a block Meka writes | `text::quote_lines`, every line behind `> ` | a fire's gate output; a background report's task output; compaction's received messages and the request a turn is answering |
| What Meka wrote into a conversation, and how a reader tells it from someone else's words | a type, never text: `ContentBlock::HarnessNote` and `Summary`, `ToolResultContent::HarnessNote`, `ImageCaption` and `LargeOutput`, `ToolUse.unparsed`; each label is rendered by one function (`conversation::harness_note_text`, `ToolResultContent::wire_part`, `ContentBlock::model_text`, compaction's summary headings, `prompt::render_inbox_item`, ACP's `notice_update`), and `crates/meka/tests/layering.rs` keeps every other file from spelling one through its `LABELS` ledger | every wire, the screen, ACP, the HTTP API, titles, search, compaction, the exports |
| What time it is, for whatever decides or records by it | `Clock`, which the store holds (`store.clock().now()`); `crates/meka/tests/layering.rs` keeps a read of the wall clock out of every file its `WALL_CLOCK_READERS` ledger does not argue for | every stamp the store writes, the agent's inbox reads and turn stamps, the retention cutoffs, the schedule sweep and the watcher, schedule creation, a parked prompt's expiry |
| Where a `MEKA_*` variable is read | `config::Environment::from_process` for the operational ones and `paths::Directories::from_environment` for the two that locate the installation, each called once, by `main`, which hands the two values down; `ResolvedConfig::resolve` takes them as arguments. `crates/meka/tests/layering.rs` keeps every other file out through its `ENVIRONMENT_READERS` ledger, and every file but `main.rs` from calling either reader | every operational override: the permission level, the standing instructions, the sandbox backend, the MCP tool timeout, and the debug-only mock switches |
| The level a call must clear | `tools::effective_permission`: the `[tools.tool_permissions]` override, else the tool's own; for a tool in hand, `required_permission_of`, on the registry and on the handle a tool holds | dispatch and the checkpoint's list, of the tool the call resolved to, through `admission_of`; the gate, `tool_load`'s listing, the catalog |
| What level a schedule's gate is checked at | `scheduler::live_permission`, reading the session row through `admit_recorded` | the sweep (`scheduler::prepare`, at the live level the watcher's `LiveLevels` reads), and `Schedules` for every host's create and listing |
| Whether a recorded level still applies | `EnabledPermissions::admit_recorded` | the runtime's opening of a stored session (`crates/meka-runtime/src/process.rs`), the scheduler |
| The refusal for a level the set does not admit | `EnabledPermissions::disabled_level`, raising `MekaError::DisabledLevel` | every change of a level, through `check_change` (the screen's `/permission`, ACP `session/set_mode` and its permission option, HTTP `PATCH`); a new session and an opening (`refuse_a_disabled_level`, `crates/meka-runtime/src/process.rs`); an import (`crates/meka-runtime/src/catalog.rs`) |
| Whether a profile name is configured | `config::require_profile`, raising `MekaError::ProfileNotConfigured` | `--profile` and `default_profile` selection (`select_profile`); the provider registry (`ProviderRegistry::require_profile`), which every admission and change of a profile resolves through; `resolve_profile_switch` and the opening's repin (`crates/meka-runtime/src/process.rs`); an installation edit of a profile (`crates/meka-runtime/src/apply.rs`, over the file the edit parsed); an archive's binding (`crates/meka-store/src/export.rs`) |
| What a session's row may move to, and what a failed write costs | `Store::update_session` taking a `SessionPatch`; a session's own change is checked (`check_change`), compared with what the session holds and with its labels as the row has them, written in one write before anything moves, refused when the store refuses it, and made when the write lands, its record without a row when the row cannot be read after it, and told again with the row once the row reads (`crates/meka-runtime/src/session.rs`; `Catalog::set_dormant` answers a dormant row's change the same way); the opening of a stored session fails on the profile's write and the project's and warns on the level's and the workspace's, and a session being created is discarded when its roots cannot be written (`crates/meka-runtime/src/process.rs`) | the session's task and the catalog's edit of a dormant row, for every host; the opening's repin; a sub-agent's follow-up (`crates/meka-runtime/src/children.rs`), recording the profile, project and level a worker runs on, where a write that fails fails the call |
| Whether a working directory is accepted, and how it is spelled | `workspace::accept_cwd`, over `judge_directory`; `cwd_filter` for a listing filter | a change of directory (`check_change`, the screen's `/cd` and HTTP `PATCH`), a new session and an opening's workspace (`crates/meka-runtime/src/process.rs`), a fork's directory (`crates/meka-runtime/src/edits.rs`); the screen's `/cd` argument (`crates/meka-tui/src/input.rs`); ACP `session/new`, `load`, `resume`, `fork`; HTTP create (`accepted_cwd`); the import asks `judge_directory` of each directory an archive names and leaves out one it refuses (`crates/meka-runtime/src/catalog.rs`); the catalog's listing and ACP's `session/list` filter with `cwd_filter` |
| Whether a session accepts an image | in the engine, `Agent::admit_turn`, against the serving profile's `vision`: the history's images through `refuse_images_the_profile_cannot_read`, whose sentence counts them and names the switch, and the prompt's through `refuse_the_prompt_s_images`, raising the doors' `MekaError::ProfileReadsNoImages`; ahead of it, each host again through `SessionRecord::refuse_images`, raising `MekaError::ProfileReadsNoImages` only when the record's `profile.reads_images` is `Some(false)`, and leaving a profile that cannot serve (`None`) to the admission's refusal of the profile: HTTP's `turn_images` and its second check after the decode (`crates/meka-http/src/turn.rs`), ACP's `session/prompt` (`crates/meka-acp/src/requests.rs`) off the record its reader holds (`Session::refuse_images`), leaving a session still opening to the engine, the screen's `attach_image` (`crates/meka-tui/src/screen.rs`) | every turn on every host, in the engine; HTTP `POST /turns`, ACP `session/prompt` and the screen's attachment, at the host |
| A session's title | `Conversation::title_within` (the first user `Append` in the log with a non-blank `Text` block or another block carrying a person's words, whitespace collapsed, `TITLE_CHARS` = 200; `TITLE_ROW_WHERE_SQL` is the same rule in SQL) | `SessionSummary`, the HTTP turn response, ACP's title update (from the session's record at the end of the turn that first gives it one, from the row on a load, resume or fork) |
| Making a persisted session resident | `Store::open_session_row`: lock first, then read | the runtime's opening of a stored session (`Runtime::session_with`, in `crates/meka-runtime/src/process.rs`), whichever host asks |
| Whether an opener refused a dormant session's lock asks again | `past_a_probe` in `crates/meka-runtime/src/process.rs`: once more after `PROBE_GRACE`, since the sweep and the watcher probe a dormant session's lock by taking it and letting it go | the opening of a stored session (`Runtime::session_with`); the catalog's edits of a dormant session under its lock (`lock_dormant`) and its delete (`Catalog::delete`) |
| Whether a project exists, and what its name may be | `crates/meka-store/src/projects.rs`: `unknown_project` refuses a name no row has with the names that do, over the connection of a door's own transaction, and `Store::require_project` asks it for a door that has none; `add_project` and `rename_project` hold a name to `entry::validate_entry_name` and refuse one taken under case folding; `remove_project` refuses while a memory or a root session names it. An archive's import plans with no connection, so its planner asks of the names the catalog read for it (`crates/meka-store/src/export.rs`) | `Store::require_project`: a change of project (`check_change`), a turn's admission (`resolve_at_admission`), an opening and a new session (`crates/meka-runtime/src/process.rs`), a session's build (`crates/meka-runtime/src/assembly.rs`); `unknown_project` inside the transaction it writes in: a memory write and a memory import (`crates/meka-store/src/memory.rs`), a project's rename and removal; an archive's import, through its planner |
| What a memory export is, and how it reads back | `memory::render_memory` writes a file and `memory::memory_from_export` reads one, with `split_memory_file` undoing the framing; `MEMORY_EXPORT_FORMAT_VERSION` in `export.toml`, brought forward by `store::migrations::bring_memory_file_forward`, which the memories door's import (`Memories::import`) alone hands a file; `MemoryStore::import` writes the snapshot in one transaction under the write doors' rules | `meka memory export`, `meka memory import` |
| Which tier a memory write lands in, and whether the name is free there | `store::memory::resolve_write_tier`, inside `MemoryStore::write`'s transaction over every tier: a named tier that holds the name is an update, an unnamed one keeps the one visible row's tier or creates in the view's own, naming the tier of the one visible holder moves it, a global and a project memory never share a name, and a name in several projects is refused where no one row is meant | every write by name, through `MemoryStore::write`; the view each door passes is `MemoryView`, the one predicate every read, update and delete by name carries |
| What a resident session's log holds | `Store::load_conversation`: the rows from the last `compact_boundary` on (`load_view_events`), images inlined, orphaned `tool_use` dropped by a repair it answers and does not write; the caller writes the repair through its `Journal` (`Agent::load_conversation`, or `Agent::save_load_repair` once an opening can no longer be refused), so the store replays the view memory holds and the session's sink is told the row; the whole log is read only by `load_events` for the readers that want history | the runtime's opening of a stored session (`crates/meka-runtime/src/process.rs`), after `claim_session`, which writes the repair after its last refusal; a sub-agent's follow-up (`crates/meka-runtime/src/children.rs`); a session reading its conversation again after a flight's task died (`crates/meka-runtime/src/session.rs`); `Agent::match_the_store` |
| Forking | `Store::fork_session_locked`, through `edits::fork`, which the runtime calls with `SourceLock::HeldByCaller` and which claims the copy in the registry as the store tells its id, ahead of its rows (`Claimant::claim_copy`), so an opening or an edit of it here waits behind the fork | every fork, whichever host asks: a resident source on its session's task (`SessionHandle::fork`), refused mid-turn, and a dormant one by the catalog under its lock (`Catalog::fork`) |
| A fork's copy its caller goes on in | `Catalog::fork_and_open`: the copy opened here before it is told created, its opening told resident as no news of its own (`Entering::Copy`), its lock handed from the fork's claim to the opening waiting behind it (`Claim`'s `lock_left`) and never let go between, and one that cannot be opened taken back under the lock its refused opening leaves in the same slot (`Catalog::take_back`, through the holder's door), deleted and told to nobody, its opening's refusal the answer; one whose delete fails stays and is told created | the screen's `/fork`, ACP `session/fork` and HTTP `POST /{id}/fork` of a root, each opening with its own options and attaching to the copy through `Runtime::session_with`; `meka session fork` and a sub-agent's copy go through `Catalog::fork`, which opens nothing |
| What an HTTP caller may do | `scope::Scoped<R>` as an extractor | every handler, by its signature |
| Whether a path may be written | `workspace::WriteScope`, built by `ToolSite::write_scope`, a sub-agent's held within its parent's as the parent stands | `file_write`, `file_edit`, `scratchpad_save_file`, `shell_execute`'s confinement |
| Whether Meka's own directories, a process's own `/proc` entries, or on macOS Meka's own descriptors by their `/dev/fd` names, may be read, with the skills store as the readable part | `workspace::ReadFence`, from the `ReadScope` `ToolSite::read_scope` builds, a sub-agent's held within its parent's as the parent stands | `crates/meka-tools/src/util.rs` for the readers, `file_find`, `file_search` |
| Whether a backend reads a profile or account key | `Backend::reads_profile_key` and `reads_account_key` (in `crates/meka-base/src/config.rs`) | `profile add`, `profile set`, `account add`, the load-time warning |
| Which account a profile bills | `config::account_for` | config validation, the provider registry |
| Whether an MCP server's config may be sent at all | `ServerEntry::refused`, a field set at construction | every connect door in `crates/meka-mcp/src/connector.rs`, `ServerEntry::reconnect` |
| How an MCP connection opens, and which protocol era it speaks | `handler::http_lifecycle` (probe, then the `initialize` fallback on the same connection) and `handler::stdio_probe` (the probe alone, on a child the connector discards when it finds a legacy server, the verdict kept in `ServerEntry::legacy_era`); `ServerEntry::protocol_version` afterwards | the stdio and HTTP arms of `connector::connect_server`, `auth::connect_http_with_oauth`; `subscriptions.rs` wherever the era changes the mechanism |
| What becomes `Connected`, and what rides onto it | `ServerEntry::adopt_connection`, which refuses a connection once a shutdown has begun | the first connect, the cold-start retry, a reconnect |
| Where a server's `tools/list_changed` and `resources/updated` go | `handler::refresh_tools_after_list_changed`, `handler::record_resource_update` | the client handler's notification arms (a 2025-11-25 server's unsolicited notifications) and the listen stream's pump in `subscriptions.rs` (a 2026-07-28 server's) |
| Where a tool sits in a request | `Registered::insert` in `crates/meka-tools/src/registry.rs`: tools that are not a server's in the order they were registered, then the servers' sorted by name, so the array does not depend on when a server listed | `register`, `register_builtin`, `replace_server_tools`, the sub-agent and gate registries |
| What a server's listing puts in a registry | `ToolRegistry::replace_server_tools`, its tools and its deferred marks in one step under both locks | `mcp_adapter::apply` for every listing a session's registry is told of, `ToolRegistry::take_staged` for the ones it staged, and `ToolRegistry::install_listings` for a sub-agent's, with the listings `RegistryHandle::gives` handed on, which asks no server |
| The rounds a request takes when a 2026-07-28 server answers `input_required` | `handler::Rounds` | `McpTool::call_tool_once`, `mcp::read_resource`, `mcp::get_prompt` |
| Whether a session is this process's to serve | `takes` in `crates/meka-runtime/src/watcher.rs`: one resident here, mid-turn or not; else, for a process that serves the sessions no other holds, one with no entry here in any phase whose lock is free | the schedule sweep and the watcher (`Watching::serve`), both in `crates/meka-runtime/src/watcher.rs`, for every host that serves |
| Whether a turn opened on inbox items is a schedule's | `inbox::fired_schedules`: every item a fire | the source of a turn a session opens on its items (`crates/meka-runtime/src/session.rs`), the turn's origin (`TurnInput::inbox`), ACP's notice of a failed inbox turn (`crates/meka-acp/src/updates.rs`) |
| Whether a fire's lateness is worth saying | `ports::FireLateness::of`: more than a minute late, or more than one occurrence | the fire's header (`prompt::render_fire`), the `late` of `InboxAppended` and `MessageAppended`, the screen's direction |
| Whether the screen may move to another session | `what_a_switch_would_stop` in `crates/meka-tui/src/held.rs`, on the held session's status: no turn or other work running, no sub-agent at work, and no background task that no stop has reached (`RunTable::unstopped` in `crates/meka-runtime/src/tree.rs`) | `/resume`, `/fork`, ahead of every side effect |
| Which schedule a typed id names, over the stored ids | `ScheduleStore::schedule_ids_matching`, through `ScheduleStore::resolve_schedule_id` | `Schedules` for every host (`/schedule`, `meka schedule`, HTTP), and the store's door `schedule_cancel` cancels through |
| Whether an HTTP write outlives its client | `outlives_its_client` behind `run_writes_to_completion` in `crates/meka-http/src/http.rs`: every method that is not safe (RFC 9110), on every route `HELD_ON_THE_CONNECTION` does not name; `state::Writes` counts them for the shutdown drain | every write route but `POST /turns`, whose held turn reads its client's hang-up as the end of the client's presence |
| The record a session is answered and announced with | `Catalog::show` in `crates/meka-runtime/src/catalog.rs`, worded by `session_response` in `crates/meka-http/src/frames.rs` | `GET`, create, fork, `PATCH`, the server feed's `session.created` and `session.updated` |
| What a client answered for a file operation | `Delegation` | `file_read`, `file_edit`, `file_write` |
| Where an image's bytes rest | `crates/meka-store/src/blobs.rs`: `externalize_images` on write, `inline_blobs` on read | writes: `PreparedEvent::from_event` on the caller's thread, then `store::sessions::insert_event`, the one door into `messages`, which every writer takes (`save_event_marking_inbox`, `save_events_atomic_marking_inbox`, a rewind, a withdrawal, `import_sessions`); the fork copies rows that came through it; reads: `Store::load_conversation` for every resume, the sub-agent follow-up and an agent reading its session again; `GET /history` and `GET /context/messages` serve the reference, `GET /blobs/{hash}` the bytes, and an export carries both |
| What a session's history holds | `LogRow::said` over the session's stretches (`Said`: a message, a compaction, a rewind, a joined prompt, or a row that says nothing), the one classifier the screen, ACP's replay and the history call, `Store::rewound` with `is_rewound` (the runs of history rows a rewind took, a kept copy standing for the row it copies, and the prompts a turn took back), and the log pages, which leave out the copies a compaction kept; `history_entries` and `Store::history_page` in `crates/meka-store/src/sessions.rs` compose them into entries | the screen's pages, ACP's `session/load` replay, `GET /v1/sessions/{id}/history`, the answers of compact and rewind (`Store::history_entry`), `conversation_search` and `conversation_read` (`Store::history_messages`), session search's matches |
| What a session has run and spent | its rows of `turns`: a turn's row is written before the turn is announced and closes from the turn's ledger (`TurnLedger`, `close_from_ledger`) with its rounds and what the compactions it ran spent (`record_compaction_spend` fills the ledger), however the turn ends: in `settle_turn`, where its opening found nothing left to open on, and from the ledger alone for a turn whose task died (`Agent::settle_dead_turn`); a compaction run between turns opens a row of its own under its compaction id (`open_compaction_turn`, `close_compaction_turn`) that its boundary names; the record's `turn_count` and `usage` are those rows counted and summed (`SPENT_COLUMNS`). The `/status` counters (`SessionStats`) are the screen's alone: a sub-agent's spend and a turn that never finished reach them too | `GET /v1/sessions`, a session's record and its events, `GET /turns`, `meka session list` and `show`, `agent_list`'s turn count, the number of a sub-agent's run (`Agent::open_worker_run`), the screen's turn-end rows |
| The sentence for a name that matches nothing | `text::unknown_name` | every refusal by name: profiles, accounts, MCP servers, configuration options, scopes, gates |
| How a terminal shows a time, a size, an id | `text::format_timestamp` with `Precision`, `text::format_size` with `KIB` and `MIB`, `text::ID_PREFIX` | every listing and status line; the wire keeps RFC 3339 and raw byte counts |
| The `Authorization` value for a token | `text::bearer` | every backend that sends one, and `crates/meka-store/src/credentials.rs` |
| How long an approval waits for an answer | `approval_limit` in `crates/meka-runtime/src/prompt.rs`: the shortest limit among the observers attending as it opens, none when one of them sets none, and `APPROVAL_TIMEOUT` (30 minutes, in `crates/meka-base/src/ports.rs`) when nobody attends | each observer's `attends`: HTTP's turn and feed readers and ACP's sessions attend with `APPROVAL_TIMEOUT`, the screen with no limit; HTTP's `responses` answers on the client's behalf (`SessionHandle::answer_for_the_client`) and attends nothing |
| How a notice serializes | `NoticeView` | SSE `notice`, the blocking response, the one-shot JSON report |
| How a request nobody watches asks the provider | `Agent::complete_with_retry`, setting `CompletionRequest::streaming` from the session's choice | the checkpoint, the summarizer, a turn under `--no-stream` |
| How an error inside a Chat Completions or Responses stream reads | `error::provider_stream_error_object`: what happened, then the object as it arrived, cut by `error::bounded_upstream_body` | the Chat Completions stream, a Responses `response.failed` and `error` frame |
| Which session a Claude subscription request names | `Agent::root_session_id` through `Attribution::root_session_id`: the root's own session, a worker's from its `WorkerLineage` | a turn's and a compaction's requests; an account read names no session |
| Whether an upstream's own words may reach a caller | `relay_provider_errors` in `crates/meka-host/src/host.rs`, bounded by `error::bounded_upstream_body` | `ProblemDetail::for_error`'s `provider_response`, `acp_error_for`'s `data` |
| What a turn or a compaction failed on, as its record keeps it | `error::RecordedFailure`, from the error by `RecordedFailure::of`: Meka's sentence, or a refusal whose remedy each surface words (`RecordedRefusal`); worded only by `RecordedFailure::sentence` with the surface's wording, `MekaError::sentence` on the shell, ACP and a Markdown export, `api_wording` (`crates/meka-http/src/errors.rs`) over HTTP | written: the `turns` row (`detail` or `refusal`), `Event::CompactionFailed`, `EngineEvent::CompactionFailed`, an archive's turns; read: `GET /turns`, a session's `last_turn`, the history, `context.compaction_failed`, a sub-agent's terminal, `meka session list` and `show`, ACP's compaction updates |
| Which URL a server may have a browser sent to | `mcp::handler::browser_url`: `http` or `https`, in its parsed form | `mcp::handler::elicit`, ahead of every host's elicitation prompt; `mcp::auth`, ahead of every `LoginPrompt::authorize_at` |
| How much of a reply is read | `error::MAX_REPLY_BYTES`, through `error::read_whole_reply` for a whole reply and `provider::sse::drive` for one streamed event; a redirect is refused ahead of either by `provider::succeeded`, since `provider::build_http_client` follows none | every provider reply, the token exchange included |
| Whether a skill's name resolves outside Meka's own store | `skills::refuse_foreign_write` / `refuse_foreign_delete`, both on `foreign_location` | `SkillCache::write`, `write_body` and `delete`, which `skill_write`, `skill_edit` and `skill_delete` write through (`skill_edit` asks it too before reading the body), `meka skill add`/`remove`, `PUT`/`DELETE /v1/skills/{name}`; the `ForeignSkill` it hands back renders with the path for a local reader and without it on the wire |
| Whether an older Meka wrote the store | `crates/meka-store/src/migrations.rs` alone | nothing else may know |

### One error, one mapping per host

`MekaError` carries the refusals the doors raise: `SessionNotFound`, `TurnInFlight { doing }`,
`EmptyPrompt`, `DisabledLevel { level, enabled }`, `ProfileNotConfigured { name, known }`,
`RequestTooLarge`, beside `SessionLocked`, `SessionNotDrivable`, `Usage` and `Config`. Each names
its `ErrorKind` (`MekaError::kind`), and each host maps the enum once:

- HTTP: `ProblemDetail::for_error` in `crates/meka-http/src/errors.rs`, each kind's status in
  `status_of`: `SessionNotFound` 404; `TurnInFlight` and `SessionLocked` 409; `EmptyPrompt`,
  `DisabledLevel`, `ProfileNotConfigured`, `Usage` and `Config` 422 under `invalid-body`, told apart
  by `detail`; `RequestTooLarge` 422 under its own `request-too-large`. The `type` URIs live under
  `https://meka.bot/errors/`.
- ACP: `acp_error_for` in `crates/meka-acp/src/errors.rs`. Everything the caller can act on is
  `InvalidParams` (`-32602`) with the `Display` as `data`, except a login that must be redone
  (`AccountLoginSpent`), whose `Display` quotes the upstream: its `data` is its sentence, with the
  quote on the relay's terms. Everything else is `InternalError`.
- Screen: an error item in the transcript, the `Display` text.
- One-shot and CLI: the `Display` on stderr and exit code 1; 130 when the turn was interrupted.

A host words a turn in flight in its own words before it maps it: ACP for a prompt and a switch of
profile or project (`start_refused`, `change_refused` in `crates/meka-acp/src/requests.rs`), HTTP
for a turn and a change that waits for idle (`turn_in_flight_conflict`, which adds the
`session_id`). No handler rewrites any other sentence.

**Two classes never travel verbatim, on either wire.** `Installation` is Meka's own sentence about
the *operator's* setup (a `[web]` client that will not build, a `base_url` shape a backend refuses):
HTTP answers a sanitized 500 and ACP an `InternalError` with the text in the log, while the screen
and the CLI print it. A `[web]` block no client can be built from fails the process at startup
(`refuse_an_unbuildable_web_client`, in `Assembly::build`).

And an upstream's own response text travels only when `[serve] relay_provider_errors` says so, which
`relay_provider_errors` in `crates/meka-host/src/host.rs` reads once for both hosts. `for_error`
attaches it as `provider_response`; `acp_error_for` appends it to `data`; both bound it with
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
| Delete | `/remove`, not the session on screen | no | `session/delete` | `DELETE /{id}` | `remove` |
| Rewind | `/rewind` | no | `/rewind` | `POST /{id}/rewind` | `rewind` |
| Compact | `/compact` | automatic only | `/compact` | `POST /{id}/compact` | `compact` |
| Export | `/export` (Markdown) | no | `/export` (Markdown) | `GET /{id}/export` | `export` |
| Import | `/import` | no | no | `POST /v1/sessions/import` | `import` |
| Profile switch | `/profile` | `--profile` at launch | `session/set_config_option` | `PATCH` `profile` | no; `meka -r --profile` repins |
| Level switch | `/permission`, Shift+Tab | `--permission` at launch | `session/set_mode`, config option | `PATCH` `permission`, live | no |
| Approvals | `/approvals` | config only | `session/set_config_option` | `PATCH` `approvals`, live | no |
| List, show | `/session`, `/status` | no | `session/list` | `GET`, `GET /{id}` | `list`, `show` |
| Cancel a turn | Esc, Ctrl+C | Ctrl+C | `session/cancel` | `POST /{id}/cancel` | no |
| Background tasks | `/task`, `show`, `cancel`; a second Ctrl+C stops them | waited for at exit, outcomes on stderr; a second Ctrl+C stops them | `/task`, `show`, `cancel` | `GET /v1/tasks`, `DELETE /v1/tasks/{task_id}` | `meka task list`, `show` |
| Schedules | `/schedule`, `show`, `cancel` | no | `/schedule`, `show`, `cancel` | `GET`, `POST /v1/schedules`, `DELETE /v1/schedules/{schedule_id}` | `meka schedule list`, `show`, `cancel` |

The screen and ACP share `COMMANDS` in `crates/meka-host/src/host.rs` for what a slash command is,
and the word shapes beside it (`TaskWords`, `ScheduleWords`, `RewindWords`), which ACP reads through
`CommandWords` with `/compact`'s. ACP advertises the eight rows with an `editor_help` as
`available_commands`, the four whose words `CommandWords` reads with their `arg_hint` as the input.

### Mid-turn

Whatever host a request arrives through, the session's task decides what it takes while a turn holds
the session; the host only words the answer. The screen alone refuses two of its own acts while a
turn runs, a switch of session and an invocation (`Screen::is_refused_now`), since either would
hold the words typed meanwhile from the turn.

- **What waits for idle is refused.** A change of the profile, the project or the working directory
  is refused while a turn runs (`check_change`), and so are a compaction, a rewind, a fork, an
  export and a delete (`Session::idle_for`) and a second turn (`Session::start`), each as
  `MekaError::TurnInFlight` naming what was refused (`doing`), which HTTP answers 409 and ACP
  `InvalidParams`. A change of the level, the approvals switch, the title or the pin is written at
  once, so an editor's toggle takes effect on the next tool call.
- **An inbox item is never refused for a turn in flight.** It is left with the session, through its
  handle (`SessionHandle::enqueue`: the screen's steer and follow-up) or the catalog
  (`Catalog::enqueue`: `POST /v1/sessions/{id}/inbox`), which writes a dormant session's row under
  its lock and tells the watcher. The row reaches the model at one of four places, all in
  `Agent::run_attributed_turn` so no host door can forget one: a `steer` or an `interrupt` at a
  round boundary, stamped `appended_at` in the same transaction
  (`save_events_atomic_marking_inbox`); an `interrupt` the moment it lands while a provider call is
  in flight; any class at the opening of the next turn a person or a background outcome starts,
  after the words; or as the opening message of a turn the session opens on them when it is idle, on
  the items it took and no later arrival (`stands_for_any`, `InboxTaken`). The item is `delivered`
  where `last_accepted_len` is stamped, which is the request the provider accepted, and
  `EngineEvent::InboxDelivered` is what the feed and the webhook relay.
- **A schedule's fire is an inbox item.** The sweep (`scheduler::run_due`, one `prepare` per due
  schedule) claims the occurrence, runs the gate, and makes one write, `ScheduleStore::queue_fire`:
  in one transaction it closes the claim (`close_claim_in`) and, only if that took, queues the fire
  (`store::inbox::queue_fire_in`), a `steer` whose origin is typed in columns of its own and decoded
  as `InboxOrigin::Fire`. An occurrence whose schedule has a fire still pending joins it under a new
  id (`QueuedFire::replaces` is the old one). The sweep runs in the watcher of every process that
  serves and tells it of each fire once the write has committed (`Waiting::Fire`); from there a fire
  is read as any item is, rendered by `prompt::render_fire` (`inbox_block`). A fire is told as
  arrived at most once, by whoever takes its note: the write notes the fire in the store's
  `SchedulerMemory` as it queues it, since a session reads its inbox from the store and can take a
  fire before the watcher's message reaches it, and `InboxChange::untold_fire` takes the note where
  the session reads what waits to open a turn on it (`Session::wake`, ahead of the turn), where an
  engine's write that took the fire answers (`Sink::in_order`, ahead of the write's report), where
  the session is handed the fire (`Session::arrived`) and where the watcher hands it to nobody
  (`Watching::tell_arrived`). A fire taken back before any of them is told as withdrawn alone. A
  cancel withdraws every fire no request has delivered in the delete's own transaction
  (`ScheduleStore::delete_schedule`, `withdraw_fires_in`) and tells each as an inbox change, through
  `Schedules::cancel` for a host and `SessionSchedules` for `schedule_cancel`. A process on its way
  out hands back the lease of each gate its stopped sweep was running (`Watcher::give_back_leases`).
- **An interrupt is decided by the loop, never by a host.** Each provider call runs under a child of
  the turn's token, and `watch_for_interrupts` cancels the child the moment the engine's `Arrivals`
  says an `interrupt` waits. In the runtime that is a cell the session's task alone writes
  (`SessionArrivals`): an interrupt left through the handle fills it at once, and one task of the
  process reads, every `INTERRUPT_POLL_INTERVAL` while a turn is in flight here, the interrupts
  another process left. A parent's `agent_steer` on a worker at work here goes through the worker's
  session, which cuts its turn at once. The call returns as it does on a stop, and
  `absorb_interrupt` reads the tokens to tell the two apart. What streamed is kept through
  `without_tool_use`, the items follow as the next user message, and the loop `continue`s in the
  same turn. Nothing streamed means the items join the user message that was cut, as a withdrawal
  and a re-append in one write, so the log still ends on an appended turn opening and
  `withdraw_unanswered_prompt` takes the items back with the prompt if the turn then fails before
  the provider accepts anything. A tool round is never cut.

## Ports

An engine is built with three ports (`crates/meka-base/src/ports.rs`): `Events`, which it tells
what it does; `Asks`, which it puts approvals and elicitations to; and `Files`, a client's files. The
runtime implements them once for every host: its `Sink` (`crates/meka-runtime/src/sink.rs`) is a
session's `Events`, and its `Asking` (`crates/meka-runtime/src/prompt.rs`) its `Asks` and its `Files`. A
sub-agent's events are `ChildEngineEvents` (`crates/meka-runtime/src/tree.rs`: its own sink, and its
parent's events for what a parent is shown), and `Unattended` stands in for all three where nobody is
behind the work. The screen, the one-shot, ACP and HTTP implement none:
each draws from the runtime's events what its column below says of the event each stands for. Where the hosts
differ:

| Event | Screen | ACP | HTTP stream | HTTP blocking | One-shot JSON | Unattended |
|-------|------|-----|-------------|---------------|---------------|--------|
| `Notice` info / warn | a dim `•` row, or a yellow `!` row | `notice` at severity `info` / `warning` when the client advertised `session.notices`, else an agent-message chunk prefixed `[Meka]` / `[Meka warn]` | `notice` event (`NoticeView`) | `notices[]` | `notices[]` | dropped |
| `ThinkingProgress` | the live `Thinking` row, with the count when the provider estimates one | dropped: the protocol has no update drawn over and replaced | `thinking.progress` event | dropped | dropped | dropped |
| `McpProgress` | the running call's progress line under its row | `tracing::info!` | `tool_call.progress` event | dropped | dropped | dropped |
| `CompactionStarted` / `CompactionFailed` | the working row's word while nothing more specific is said; a failure is the command's or the turn's to report | `compaction_update` `in_progress`, then `failed` or `cancelled`, for a client that advertised `session.compaction`; otherwise a `think` card opened, then closed as failed | `context.compacting` / `context.compaction_failed` events | dropped | dropped | dropped |
| `Compacted` | the `→← Context compacted` rule, which opens to the record's headline and departures, the checkpoint's rounds and the summary as written, live and on a replay of the log alike | `compaction_update` `completed` with the summary and the record in `_meta.compaction`, or the card closed under the record's headline for a client without the entry, its first report on a replay, which then sends the record's checkpoint calls as `CheckpointCallCompleted` does | `context.compacted` event | dropped; `GET /history` carries the record on the compaction's item, `GET /context/messages` on the summary | `compactions[]` | dropped |
| `CheckpointCallCompleted` (a compaction checkpoint's call finished) | dropped: the compaction's row shows the checkpoint from its record once it lands | a finished `tool_call` under `<compaction id>/<n>`, or the update that completes the card the call's approval prompt opened | dropped: `GET /history` carries the record | dropped | dropped | dropped |
| `ToolCallDropped` (a call nothing will run: its round was cut or recovered from, or a retried stream did not bring it again) | the call's row goes, found by its id and whether it had started | the card of one that had started closed `failed`, a terminal it opened ended | dropped: the turn's terminal settles it | dropped | dropped | dropped |
| Approval with nobody to ask | warn `approval_refused_without_asking`, deny (the screen is gone) | asks the client; deny after `APPROVAL_TIMEOUT`, `Canceled` on cancel | `approval.requested` event while a streaming client or a feed reader with `attend=true` is there; deny after `APPROVAL_TIMEOUT`, `Canceled` when the last of them leaves; refused with a warn notice otherwise, unless the session declared `answers_prompts_on_return` and no request holds the turn, in which case it parks and waits out `APPROVAL_TIMEOUT` | as HTTP stream: a feed attendee answers a JSON request's prompt too; without one, warn notice, deny, the same capability aside | warn `approval_refused_without_asking`, deny | deny |
| Elicitation | asks the screen; warn `elicitation_declined` and decline when it is gone | `elicitation/create`; warn `elicitation_declined` and decline when the client lacks the mode or two sessions have calls in flight on the connection it arrived on | warn `elicitation_declined`, decline | same | warn `elicitation_declined`, decline | decline |
| `NoAnswer` (a reply with no words and no call) | a `The model returned no answer` row, as a replay of the log says it | dropped: the turn's stop says how it ended | dropped | dropped: `messages` holds the reply as returned | dropped; the plain one-shot warns on stderr | dropped |
| `ReplyStopped` (a reply that made calls stopped for a reason a round does not) | a row saying how, `Reply hit the output limit`, after the round's results, as a replay says it | dropped: the protocol has no place for it | dropped | dropped | dropped | dropped |
| `RedactedThinking` (a thinking block the provider withheld) | a `[redacted thinking]` thinking row | a thought chunk in the same words | `thinking.redacted` event, with `supports_reasoning_stream` | dropped: `messages` carries the `redacted_thinking` block | dropped | dropped |
| `TurnOpened` (the level a turn opened under) | the turn's prompts take the level's color on their bar | dropped: the protocol has no place for it | dropped: the turn's record carries it | the in-flight turn's `permission` | dropped | dropped |
| `InboxAppended` (inbox items added behind a round's results, a nudge or a prompt an interrupt cut) | each item another client posted drawn as a prompt where it lands; one the screen enqueued itself is already drawn; a fire a dim `• Schedule <id> fired …` row, with the lateness the event's `late` carries | `UserMessageChunk` per item, a fire's included | dropped: `inbox.delivered` says it, and the messages hold its words | dropped | dropped | dropped |
| `MessageAppended` (the message a turn opens with, whoever opened it, or one appended whole after a reply or an interrupt) | a dim `• Schedule <id> fired: …` (with the lateness the event's `late` carries) or `• Background task <id> …` row per fire or report block; an inbox item another client posted is drawn as a prompt with its `(steer)` note, one the screen enqueued itself is already drawn; the person's words are drawn as typed | `UserMessageChunk` per `scheduled` or `inbox` block; a `background_report` block is a finished tool call for each task, the task under `_meta.background`; the editor's own words are not echoed | `message.appended` event (`MessageBody`), re-issued with `resumed: true` to a client joining mid-turn | the opening, first in `messages[]` | a paragraph break | dropped |
| Inbox turn failure (a turn the host opened on inbox items, a fire's included) | a red `■` row, `! Interrupted` on a cancel; then `• Trying … again at …` while its items wait for another try, `! Gave up on …` for each one given up on | warn notice `Schedule '<id>' failed: ...` (one schedule's fires), `The scheduled turn failed: ...` (several), `The inbox turn failed: ...`, a turn refused before it starts included; info `… was interrupted.`; then info `Trying … again at …` or warn `Gave up on …` | the turn's terminal; `inbox.deferred` or `inbox.failed` on the feed and the webhooks; the `turn.finished` or `turn.failed` webhook | same webhooks | no inbox driver | n/a |

The inbox-turn failure row comes from the runtime's inbox events: on HTTP as
`crates/meka-http/src/frames.rs` tells them (`inbox.deferred`, `inbox.failed` and the turn's
terminal), at the turn's end on the
screen (`crates/meka-tui/src/model/events.rs`), and once read in ACP
(`crates/meka-acp/src/updates.rs`), the failure first, then each item given up on and one put-off, the screen's and ACP's worded by
`render::deferral_notice` and `give_up_notice`. A fire
takes no hook of its own: the agent emits `InboxAppended` or `MessageAppended` where it appends one,
which is the one place every door passes, so a fire a client's turn reads is announced as one that
opens a turn is.

ACP sends each tool call under an id `CallIds` (`crates/meka-acp/src/cards.rs`) gives it, since a
provider may give one id to every call or reuse its ids each round: the provider's own id the first time the
session sends it, else one minted with a token unique to the session's translator, and always a
minted one when the session was opened as `EditorThread::Inherited` (resume, fork, a reopen after it
was let go for idleness), whose thread the editor already holds. Every event about a call after its
start, an approval prompt's `PromptedCall::Announced` included, goes under that id, the oldest
still running under the provider's id, and `session/load`'s replay goes through the same
`CallIds`, so a live call after it is told apart from the replayed ones. A sub-agent's activity goes
on the oldest card still open under its `agent_spawn` call's id (`CallIds::current`). A call
dropped unrun, or one still running when the turn ends, is closed `failed`, unless a
`session/cancel` stopped the turn, which the client marks. A call in the background shows nothing
live, its call having returned: a command streams no output (`OutputRelay::for_call`) and a
sub-agent rolls no activity into the card, both because `ToolContext::live_call_id` is `None`.

ACP sends a message's chunks under one `messageId` (`crates/meka-acp/src/messages.rs`): a reply's
words and thoughts, and a user row's blocks. Where a row is what is drawn (every replayed message,
a live user row's echo, a live reply no part drew) the id is the row's position. A reply drawn from
its parts has no row yet, so it goes under an id minted at its first part and kept in
`Updates::drawn` until its row arrives; a later load replays it under its row's, which the
protocol allows. A line of Meka's own sent as a chunk (`notice_update`, `own_paragraph`) is no
message of the conversation and carries none, and an editor joins it to the message beside it.

## Building

The root `Cargo.toml` is the workspace alone, and the `meka` package is `crates/meka`; every crate
is a default member, so a plain `cargo build`, `test`, `clippy` or `doc` at the root covers all of
them, and the version, the dependencies' versions and the lints are stated there once.

Two Cargo features shape a build. `serve`, on by default, is `meka serve`: the HTTP API and the
dependencies only it needs, so `--no-default-features` builds a Meka without one; `meka-http` is
an optional dependency `serve` turns on. `mock-provider` compiles in
`crates/meka-provider/src/mock.rs`,
the scripted provider the test suites drive every host with; debug builds carry it regardless, and
CI enables it so a release-profile build is testable too. A shipped artifact is built without it. At
run time, `MEKA_MOCK_PROVIDER=1` selects that provider on every host and `MEKA_MOCK_PROVIDER_SCRIPT`
names the JSON script it plays back; both reach `ResolvedConfig::resolve` in the
`config::Environment` that `main` read, like every other operational `MEKA_*` variable, and are
acted on by `Assembly::build`.

The integration crates are gated on the same fact: `crates/meka/tests/acp.rs` and
`crates/meka/tests/cli.rs` carry `#![cfg(any(debug_assertions, feature = "mock-provider"))]`;
`crates/meka/tests/serve.rs` and `crates/meka/tests/multiprocess.rs` add `feature = "serve"`;
`crates/meka/tests/tui_pty.rs` adds `unix`. Only `crates/meka/tests/layering.rs` runs
unconditionally. A module's unit tests are a file of their own beside it (`tests.rs` in the
directory named for the module, in whichever crate holds it), which the module declares under
`#[cfg(test)]`. They open the store with `Store::for_test()`, an in-memory database at the current
schema, and a test that needs an installation builds a `paths::Directories` over a temporary
directory; only `main` reads the real one from the environment. A test-only item that another
crate's tests borrow is behind its crate's `testing` feature, which only a dev-dependency turns on.
The integration crates share `crates/meka/tests/harness/support.rs`, whose `Install` is a temporary
root with a config directory, a data directory and a work directory; `Install::env` points a `meka`
command at it (`MEKA_CONFIG_DIR`, `MEKA_DATA_DIR`, `HOME`, `XDG_*`, `MEKA_MOCK_PROVIDER=1`, the
script when one was written) and `Install::meka(args)` builds one.

The exact gate CI runs is in `AGENTS.md` under "Build gate"; run it before declaring a change done,
since clippy and rustdoc deny warnings there and not locally. A one-shot migration script is not
in the repository: it is attached to its release as an asset by hand and carries its own
`--self-test` fixture.
