# ACP (Agent Client Protocol)

`meka acp` speaks the [Agent Client Protocol](https://agentclientprotocol.com/) over stdio so editor / web / messenger clients can drive a Meka turn end to end. Where [Interactive mode](./interactive-mode.md) and [One-shot mode](./one-shot-mode.md) are for humans, ACP is for *programs* that want to host Meka inside a richer UI: streamed diffs, native apply-buttons, hosted terminals, and slash-command palettes.

This page describes what Meka's ACP surface looks like to a client. Editor-specific setup belongs in each editor's own documentation; the protocol contract is the same everywhere.

## Starting an ACP server

```bash
meka acp
```

The process speaks JSON-RPC 2.0 with newline framing on stdio. There is no human-facing prompt; the binary is meant to be spawned by a client that owns the conversation. The client sends `initialize`, then `session/new` (or `session/load` / `session/resume`), then a series of `session/prompt` calls.

A few flags are worth knowing:

| Flag | Effect |
|------|--------|
| `-v` | Logs to stderr at `info` (incoming client identity, session lifecycle). |
| `-vv` | `debug` (per-request JSON-RPC diagnostics). |
| `RUST_LOG=meka=trace` | Trace level. |

`-r` and `--project` are refused rather than ignored: each names one run's session, and this host creates one per `session/new`, each naming its own profile and project. A new session starts on the host's default profile and on no project; move either with `session/set_config_option`, and `session/load` restores whichever a session already recorded. `--profile` is accepted, since it selects which configured profile a session gets when it names none, which is a property of the connection rather than of one session.

On startup, after the client's `initialize` arrives, Meka logs `ACP client connected: <name> <version>` so you can confirm the client identity under `-v`.

## What Meka advertises (`agentCapabilities`)

These are returned in `InitializeResponse.agentCapabilities`:

- **`loadSession: true`**: the client may call `session/load` with any persisted session id.
- **`sessionCapabilities.list`**: the client may call `session/list` to browse the persisted session catalog (cwd-filtered, cursor-paginated; sub-agent audit sessions are hidden).
- **`sessionCapabilities.delete`**: the client may delete a session it lists with `session/delete`.
- **`sessionCapabilities.resume`**: the client may adopt a persisted session id without replaying history.
- **`sessionCapabilities.fork`**: the client may branch a copy off a persisted session (see [Forking](#forking)). **Unstable** in the protocol.
- **`sessionCapabilities.close`**: the client may release the active session slot.
- **`sessionCapabilities.additionalDirectories`**: the client may send extra workspace roots on `session/new`, `session/load`, and `session/resume` (see [Multi-root workspaces](#multi-root-workspaces)).
- **`promptCapabilities.embeddedContext: true`**: the client may inline @-mentioned file contents as embedded `resource` blocks (see [Prompt turn](#prompt-turn)).
- **`promptCapabilities.image`**: follows the process default profile's `vision` flag (default `true`; set `vision = false` in `[profiles.<name>]` for a text-only model). Per connection rather than per session, because `initialize` is answered before any session exists. Whether a given `session/prompt` accepts an image block is decided per session from the profile that session runs on, so a session moved onto a text-only profile refuses attachments even on a connection that advertised `image`.

`mcpCapabilities` is intentionally **not** advertised. Meka is itself an MCP client, but the servers it consumes are configured via Meka's own `config.toml` rather than the `mcpServers` field on `session/new`. Advertising HTTP/SSE while silently ignoring the client's array would have been misleading; the marker will return when client-supplied MCP server connections are actually implemented.

`agentInfo` carries the identifier `"meka"` as its `name`, the display name `"Meka"` as its `title`, and the running binary version.

## What Meka consumes (`clientCapabilities`)

The client advertises these in `InitializeRequest.clientCapabilities`; Meka stashes them and lets the built-in tools route accordingly:

- **`fs.readTextFile: true`**: used only with [`[acp].client_filesystem`](../configuration/config-file.md#acp) on. `file_read` then issues `fs/read_text_file { sessionId, path, line?, limit? }` so the client serves the *in-buffer* view of the file, when the client also takes writes. A regex read fetches the file the same way and filters it; an image read has no `fs/*` analog and stays local.
- **`fs.writeTextFile: true`**: used only under the same key. `file_write` and `file_edit`'s apply step then issue `fs/write_text_file { sessionId, path, content }`. Meka attaches diff metadata to the `tool_call_update` either way so clients with an apply-diff UI can render it, as it does for `skill_write`, whose file is in Meka's store; a memory write, which has no file, and a delete, which leaves no text after, carry their change as a unified diff in a `diff` code block instead.
- **`terminal`**: not consumed. It means "I implement `terminal/*`", i.e. the agent may run commands *in the client*, which Meka never does. See [Shell commands stay inside Meka](#shell-commands-stay-inside-meka).
- **`_meta.terminal_output: true`**: the client renders agent-owned terminals, so `shell_execute` output is streamed into a real terminal instead of a code block. A *rendering* choice only: Meka still spawns and sandboxes the process either way. Advertised by Zed; independent of the `terminal` capability above.
- **`elicitation.form` / `elicitation.url`**: when an MCP server asks the user for input mid-tool-call, Meka issues `elicitation/create` so the prompt renders in the editor. The two are advertised independently and checked separately: a server asking for a form when only `url` is advertised is declined rather than sent. Without the capability Meka declines every elicitation, which is what it did unconditionally before. The request's `message` opens with `MCP server '<name>': ` ahead of the server's words on one line, since the protocol has no field for who asks, and a URL is only ever an `http` or `https` one. Elicitations raised inside a sub-agent forward to the parent session, like permission prompts.
- **`session.compaction`**: the client renders a compaction entry, so every compaction goes out as a `compaction_update`; without it, as a tool call card. See [Prompt turn](#prompt-turn). Advertised by Zed.
- **`session.notices`**: the client presents notices outside the transcript, so an advisory Meka raises goes out as a `notice`; without it, as a `[Meka]` chunk. Advertised by Zed.

If the client omits a capability, the matching tool falls back to local syscalls; the user-visible behavior is the same as `meka` on the screen.

Without [`[acp].client_filesystem`](../configuration/config-file.md#acp), which is off by default, the two `fs` capabilities go unused: `file_read`, `file_edit` and `file_write` work on the disk whatever the client advertises, and send no `fs/*` request.

## Shell commands stay inside Meka

`shell_execute` never runs in the client's terminal, whatever the client advertises and whatever the permission level. Meka spawns the process itself so everything it wraps a command in keeps applying: the sandbox that `read` and `workspace` depend on (Landlock / bwrap / sandbox-exec / restricted token), the environment scrub that keeps API keys out of the child, the per-session cwd from `/cd`, the timeout, and the process-group kill that reaches backgrounded grandchildren. The client's `terminal/*` offers none of that.

Meka used to delegate in any level other than `read`, which made every sandboxed level a bypass: Meka would refuse to run at all when no sandbox backend was available, then hand the same command to an unsandboxed editor terminal. Delegation is gone rather than narrowed, so `workspace` keeps its boundary here exactly as it does on the screen.

### Live output

Because Meka owns the process, it streams the output: while a command runs, what it has printed so far is pushed into the open tool call, so an editor shows a build or a test run progressing instead of a spinner. Updates are coalesced to at most one per 150 ms. stdout and stderr are interleaved in the live view, the way a terminal shows them, while the result the model sees keeps them separated.

How that output is drawn depends on the client:

**Clients advertising `_meta.terminal_output`** get an *agent-owned terminal*. Meka announces one on the tool call, appends each chunk to it as it arrives, and closes it with the command's real exit code and signal. The client renders a genuine terminal: ANSI color, selection, full scrollback, and an expandable view in the tool call. Meka still spawns and sandboxes the process; the client only draws the bytes it is handed. Nothing is executed on the client side, and no `terminal/*` request is ever sent.

**Everything else** gets a `console` code block, fenced with more backticks than any line of the output opens with, replaced on each update with a trailing window of the output. The complete output arrives in the final update when the command exits.

The terminal path uses an extension rather than ACP proper: `_meta.terminal_info` to announce the terminal (on the opening `tool_call`, which is where clients read it), `_meta.terminal_output` to append, `_meta.terminal_exit` to close it with the command's real exit code. The convention comes from codex-acp, claude-agent-acp emits the same shape, and Zed consumes it, advertising `_meta.terminal_output: true` to say so. Gating on that key rather than on `terminal` matters: a client that implements `terminal/*` but not these frames cannot resolve the terminal, and would render nothing at all for it.

This is deliberately temporary. ACP v2 standardizes agent-owned terminals as `terminal_update` / `terminal_output_chunk`, and Meka should move to those once a client implements them; v2 is still a draft schema (`v2.0.0-alpha.N`, behind an off-by-default feature flag) that nothing speaks yet.

### When the client won't serve a path

This applies with [`[acp].client_filesystem`](../configuration/config-file.md#acp) on; without it Meka asks the client for no path.

Editors differ in which paths they will serve: Zed answers only for the project it has open, another client may serve any absolute path. Meka models none of these rules. It asks per path and routes on the answer:

- **`ResourceNotFound` (`-32002`)** means the client will not serve this path, so it holds no buffer for it. Meka reads or writes the file locally, and a *write* says so in the tool result: the change still appears in that tool call's diff, but not in the editor's buffer or undo history. This is what keeps ACP as capable as the terminal: the agent can read and edit its own skills, prompts, and configuration even though they live outside the project.
- **Any other error** means the client may own the file and hold unsaved changes for it, so the tool call fails instead of routing around the client. Reading on-disk bytes would hand the model a stale view of a file the user is editing, and writing them back would overwrite unsaved work.

The route is chosen once per tool call by the read, not per request: `file_edit` and `file_write` write back through whichever filesystem they read from, so a diff taken from the editor's buffer isn't applied to disk while the buffer keeps the old content. The read is also the more reliable signal: Zed reports an out-of-project path as `ResourceNotFound` on `fs/read_text_file` but as a generic error on `fs/write_text_file`, so a route chosen from the write's own error would never recognize it.

A client advertising `fs.readTextFile` but not `fs.writeTextFile` leaves the write to Meka, so `file_read`, `file_edit` and `file_write` read the file from disk as well: what the model reads is what its edit is computed from, and the edit lands where it was computed. The client still holds a buffer for the file, which the write diverges from; the tool result discloses that with its own note.

## Session lifecycle

Any number of sessions can coexist in one `meka acp` process, each with its own cwd, permission level and conversation. Prompts on different sessions run in parallel; a second `session/prompt` for a session that already has one in flight is refused with `InvalidParams`, unless it is a [local command](#slash-commands). The session row is also locked on disk (the same lock the screen uses), so two `meka` processes can't simultaneously write events for the same session id.

A session the editor has open also takes turns nobody prompted. Whatever waits in its inbox while no turn runs, a [schedule](./scheduling.md)'s fire or a message another process left there, opens a turn of its own, streamed like any other, and a `session/prompt` sent while it runs is refused with `InvalidParams` (`cannot prompt while a turn is in flight; cancel it first`), a local command apart; `session/cancel` stops it.

An unknown `sessionId`, a session closed while the request was on its way, a request that arrives as the process is leaving, a session another Meka process holds, a sub-agent's id, a turn over the profile's `max_request_bytes`, a profile `config.toml` no longer has and a subscription account that must sign in again are all refused with `InvalidParams`, the last carrying the provider's text on the terms below; `InternalError` is reserved for faults in Meka or below it.

What an `InternalError`'s `data` carries follows the same policy the HTTP API applies to a failed turn, so a deployment cannot have one surface withhold what the other publishes:

- The provider's own response text travels only when [`[serve] relay_provider_errors`](../configuration/config-file.md#serverelay_provider_errors) is on, which is the default. It can name the *operator's* account with the provider and its rate-limit posture; turn the key off and `data` carries Meka's sentence alone. Relayed text is capped at 4 KiB with the cut marked, and the full text goes to the Meka log either way.
- An MCP server's connection reason never travels. The server *names* do, since that is the part to act on; the reason is Meka's own subprocess text and has carried a command line and its path.
- A store or filesystem failure, and a `[web]`/`base_url` misconfiguration, never travel: they name Meka's own directories or the operator's config. `data` says where the detail went.

- **`session/new { cwd, mcpServers }`**: mints a fresh persisted session, captures the cwd, takes the on-disk session lock, returns the session id and the current `SessionMode` state. `mcpServers` is ignored, with a warning naming how many entries were dropped; Meka's servers come from `config.toml`. On this and every other door, `cwd` must be an existing directory and is recorded in its canonical spelling (symlinks resolved), the rule the screen's `/cd` and the HTTP API apply too; anything else is `InvalidParams`.
- **`session/load { sessionId, cwd, mcpServers }`**: replays the session's history, the whole of it, as a stream of `session/update` notifications (`user_message_chunk`, `agent_message_chunk`, `agent_thought_chunk`, `tool_call`, `tool_call_update`) before the response. The turns before a compaction are replayed too, and the compaction is said where it happened, as the live run said it: a completed `compaction_update` to a client that advertised `session.compaction`, else a completed card, then the calls its checkpoint made; never the summary as a user turn. A compaction that failed or was stopped is replayed as it was told live: opened, the calls its checkpoint made, then `failed` or `cancelled`. A reply that was stopped, interrupted or failed before it ended replays its words, its reasoning, and the calls it had written, which never ran and close as `failed`. One of those calls recorded with arguments Meka could not read is left out, since the call the reply was still writing, which was never shown, is recorded the same way. A history that cannot be read to its end is replayed as far as it reads, with a warning that the rest is missing. The recent turns a compaction kept are replayed once. A background report replays as the cards the live run sent, one per task, from the session's task rows, or as one bare card titled `Background task report` once those rows are gone, never as the words the model read. A skill invoked by name replays as `/<skill-name>` and the words typed with it, never as its body; an MCP prompt invoked on the screen, which an editor has no command for, as the stage direction the screen says and then those words. A result is reported as the live run reported it, with the change it recorded and the result as `rawOutput`; a file edit's change comes as a unified diff in a `diff` code block, since the log keeps the change and not the file, and a command's output too large to keep inline shows its opening, since the log keeps no window of it. Orphan tool calls (the persisted log stopped mid-tool) are closed out with a `failed` status so the client's UI doesn't render a stuck spinner. If the client's `cwd` differs from the persisted one, Meka updates the persisted row to match; the client wins, but only once the session has actually opened, so a load Meka refuses (a sub-agent's id, a profile that has left `config.toml`, an account with no stored credential) leaves the session's recorded directory and roots exactly as they were. `mcpServers` is ignored silently here and on `session/resume`. A sub-agent's id is refused with `InvalidParams` before the session is locked; continue that conversation with `agent_followup` from the parent instead.
- **`session/list { cwd?, cursor? }`**: paginated index. Filtered to the requested cwd when present, compared in the canonical spelling every session records; sub-agent sessions are always hidden. `nextCursor` is opaque; round-trip it back to keep paging.
- **`session/resume { sessionId, cwd, mcpServers }`**: adopts the session id without replaying. Use this when the client already has the history rendered. Same cwd-update behavior as `session/load`, including that a refused resume writes nothing. A sub-agent's id is refused on the same terms as `session/load`.
- **`session/fork { sessionId, cwd, additionalDirectories, mcpServers }`**: copies the session's conversation into a new persisted session, adopts the copy as active, and returns its id. The source is left open and untouched. See [Forking](#forking).
- **`session/close { sessionId }`**: cancels the session's work as `session/cancel` does: stops any in-flight prompt, which answers `stopReason: "cancelled"` whatever its turn ends on, and with it an `fs/*` request in progress, waits for that turn to end and, for up to 2 seconds, for the background work the session started to stop, then releases the on-disk session lock and lets the session go. A `session/load` of the session while it waits gives a turn that ignores its stop 2 seconds more, then gives it up, so the load is not held for good. Closing is idempotent: a session that is not open (closed already, never opened, or unknown) is answered `{}`, as one that was.
- **`session/delete { sessionId }`**: deletes the session and its sub-agents as `meka session remove` does (a pin does not keep it, and its schedules go with it), once its background work and sub-agents have stopped, and answers `{}`, also for an id no session has, whatever its shape, as the protocol asks of a session that never existed. A session with a turn in flight is refused with `InvalidParams` (`cannot delete the session while a turn is in flight; cancel it first`), and so is one another Meka process holds. One the client has open is deleted too: nothing is sent for it after the answer, and from then on a request naming it is answered as for a session that never existed.
- **`session/cancel { sessionId }`**: interrupts the active `session/prompt`. Every prompt not yet answered when the cancel arrives answers `stopReason: "cancelled"`, even when its turn completes all the same or had already ended. A cancel sent straight after a prompt still stops that prompt, even if it arrives before the turn has started or while the session is being reopened. A cancel with nothing to stop is discarded rather than saved. Interrupting a turn, canceling twice, or canceling while idle all leave the next prompt you send to run normally.
- **`session/set_mode { sessionId, modeId }`**: sets the session's permission level. A level outside `[permissions].enabled` is refused with `InvalidParams`. On success, Meka emits `session/update: current_mode_update`. The flip is atomic and applies to the *next* tool call within an in-flight turn; no need to wait for the turn to finish.
- **`session/set_config_option { sessionId, configId, value }`**: sets one of the entries in `configOptions`. Returns the full list with its new values. See [Session config options](#session-config-options).

`session/new`, `session/load`, `session/resume` and `session/fork` all answer with `modes` and `configOptions`, and each is followed by an `available_commands_update` (see [Slash commands](#slash-commands)). `--additional-workspace-directory` on the `meka acp` command line adds to every session's workspace, beside whatever the client sent as `additionalDirectories`; those are the session's additional workspace directories at every level, writable at `workspace` and read-only at `read` as the working directory is, since `session/set_mode` moves the level while the session runs. `--additional-readable-directory` adds what every session reads beyond its workspace.

### Idle sessions are released

A session with no activity for 24 hours is let go then, releasing its lock and the tools it holds.
Only what Meka holds in memory goes, and the next `session/prompt`, `session/set_mode` or
`session/set_config_option` naming it reopens it, in the directory and with the roots its row
records, so a client that keeps a thread open needs no special handling; `session/load` reopens it
with its history, as it does one from a previous run. Sticky approval answers go with it, so they
reset here as they do on `session/close`.

`session/close` is optional in the protocol and several editors never send one, which is what this
answers. Each open session holds its tools, its MCP registry and an open file lock, none of them
reachable from anywhere else meanwhile. The window is not configurable; it matches
[`[serve]`](../configuration/config-file.md#serve)'s default for the same mechanism.

## Prompt turn

A `session/prompt` carries a `prompt` array of `ContentBlock`s. Meka accepts:

- **`text`**: the baseline.
- **`resource_link`**: the model reads it as a `<resource_link name="…" uri="…">description</resource_link>` tag where the link sits among the words; Meka does not fetch the resource server-side. A block that declares a MIME type adds ` mime="…"` to the tag, here and on `resource` below.
- **`resource`** (embedded @-mention contents): a text resource is read as a `<resource uri="…">…contents…</resource>` tag where it sits; a binary (blob) resource becomes a self-closing `<resource uri="…" encoding="base64"/>` marker (the payload is not inlined).

Each resource is stored in its place among the words, so a session's title reads the words around it, and `session/load` replays it as a `resource_link` named as the editor named it (an embedded resource by the last segment of its URI) rather than as its contents. A prompt that opens with `/<skill-name>` is the skill's invocation, whole: the model reads the words and the files sent with them, then the skill's body, and `session/load` replays it as the command and those words, each file as its `@name`.
- **`image`**: accepted only when the profile has vision on. The payload is normalized through Meka's image pipeline (size cap, format conversion) and forwarded to the model as native vision input (Claude `image`, OpenAI chat `image_url`, Codex `input_image`).

`audio` blocks (and `image` when `vision = false`) produce `InvalidParams`.

Images travel in the other direction too: when a tool looks at one (`file_read` on an image file,
`image_render`, `web_fetch` on an image URL), the picture is forwarded on that tool call as an
`image` content block rather than a placeholder, so the client renders what the model was shown.

While the turn runs, Meka streams `session/update` notifications:

- `agent_message_chunk` for each piece of assistant text.
- `agent_thought_chunk` for each piece of reasoning as it streams, on a backend that returns readable reasoning; a block the provider withheld is one chunk saying so.
- A `messageId` on each chunk of a message of the conversation, an `agent_message_chunk`, an `agent_thought_chunk` or a `user_message_chunk`: the chunks of one message share it, a reply's text and reasoning alike, and the next message's carry another, so a client tells two replies apart with no tool call between them. An id holds only until the session is loaded again: `session/load` may replay a message under another, and replays under another every reply that was sent chunk by chunk as the model wrote it. A line of Meka's own sent as an `agent_message_chunk` (a `[Meka]` notice, a stage direction, a local command's output) is no message of the conversation and carries none.
- `tool_call` when a tool starts, with `kind`, `status: "in_progress"`, an absolute `locations` array (relative paths resolved against the session cwd, with the start line for `file_read`), the raw input, and a human-readable `title`. The title is the tool's name followed by the argument that identifies the call, so editors show what's running rather than the bare tool name: `file_read <path>` / `file_edit <path>` / `file_write <path>`, `web_fetch <url>`, and the same under an MCP tool's own name. `shell_execute` is the exception: its title is the command itself, whole and with its line breaks, because a client renders an `execute` call's title as the command (Zed shows it in the terminal card and copies it from there, and shows no `rawInput` for that kind). This is also what claude-agent-acp sends.
- `tool_call_update` when a tool finishes, with the final `status` (`completed` / `failed`), a `content` array, and `raw_output` (the structured tool result). A call that never ran, its stream cut after it arrived, is closed `failed` before the turn's next round, or when the turn ends there; one a `session/cancel` stopped is left for the client to mark, as the protocol has it mark every call unfinished at a cancel. A command left running in the background streams nothing more to its call. `shell_execute` output is wrapped in a fenced `console` code block so editors render it monospaced; `file_edit` and `file_write` populate diff content blocks so clients can render the apply-diff UI. (An output too large to keep inline is saved to the scratchpad, and `raw_output` is what the session's history holds of it, live and on a replay: the large output naming the entry that holds it whole. The content shows its opening, except that a command drawn as text while it ran keeps the window it was showing, with what the result says around the output (why Meka ended the command ahead of it, the exit code after it), and a terminal its scrollback.) A call goes under the id the provider gave it, unless the session has already sent a call under that id (some providers reuse theirs every round, or give none) or the editor's thread came from before (`session/resume`, `session/fork`, a session reopened after it was let go for idleness), in which case under one Meka makes unique; every report of the call goes under the same id.
- `plan` whenever a `checklist_add` or `checklist_edit` call changes the [checklist](checklist.md), so clients with a plan panel (e.g. Zed) render the open items. A deferred item is `pending` there, with what it waits on in its text; an emptied list is an empty plan.
- `session_info_update` once per session, at the end of the turn that gave it a title, an inbox turn or a failed one too, carrying the title (the first user message's words, cut to 200 characters) so a freshly created or loaded tab gets a label without a `session/list` call.
- `compaction_update` for every compaction, automatic ones included, when the client advertised `session.compaction` on `initialize`: `in_progress` under a `compactionId` when it begins, then `completed` with the summary as the model wrote it, `failed` with the error, or `cancelled` when you stopped it. `_meta.compaction` carries Meka's facts: `trigger` from the start, and once it lands the fields of the HTTP API's [`context.compacted`](http-api.md#event-types) event. A client without the capability gets a `tool_call` of kind `think` instead, as claude-agent-acp sends one: titled "Compacting the conversation" while it runs, then completed under the compaction record's own sentence with what set it apart and the summary as its content and those facts as its `rawOutput`, or failed with the error ("Interrupted" when you stopped it). Each call its checkpoint makes (the memories it writes, the files it reads) is told as it finishes, a finished `tool_call` carrying its result under an id that begins with the compaction's, however the compaction then ends; a load shows them after the compaction.
- `notice` for an advisory Meka itself raised during the turn (a lost write, an MCP elicitation it declined on your behalf), and for what a provider said about why a reply was declined or filtered, in the provider's words, when the client advertised `session.notices` on `initialize`: `severity` is `info` or `warning`, and `title` carries the words the screen shows. A client without the capability gets the same words as an `agent_message_chunk` prefixed `[Meka]`, `[Meka warn]` for a warning, which is for the person reading the transcript; a client that wants the severity advertises `session.notices`. A turn Meka opened itself, on a schedule's fire or another inbox item, that failed, was interrupted or could not start is reported the same way, since it has no `session/prompt` response to carry its outcome: `Schedule '1a2b3c4d' failed: …` or `The inbox turn failed: …` as a warning, then `Trying schedule 1a2b3c4d's fire again at …` (`Trying the message again at …`) when it waits for another try, or `Gave up on …` with the reason as a warning when it will not be tried again.
- `tool_call` for each finished [background task](background.md) the model was shown, where its report landed: a card Meka opens already closed, `completed`, or `failed` for a task that failed, was canceled or was interrupted. Its `title` is the screen's stage direction (`Background task 7f3a1c22 finished after 12m 4s`); its content says what was started, in the words the task's own call was titled with, and then what the task returned, a command and its output as `console` blocks; `_meta.background.task` is the task as `GET /v1/tasks` lists it, and the card's id is `background/<task id>`. It is a card whatever the client advertised and never a `notice`, since a report is part of the session's history: `session/load` replays the same card. The report the model read is shown to no client.
- A `user_message_chunk` carrying a schedule's fire as the model read it, header and gate output included, pushed by Meka itself where a turn read it: ahead of the reply of a turn the fire opened, or after the tool calls of the round a running turn read it behind. The transcript shows what the agent is answering. A message another process left in the session's inbox is pushed the same way.
- `usage_update` after every provider round, carrying `used` (tokens currently in context: all input tiers plus output) and `size` (the model's context window), so clients with a context gauge (e.g. Zed) show how full the window is while a long tool loop runs rather than once it ends; a turn that fails or is canceled reports its rounds too, and a compaction reports the estimate it leaves. One more on `session/new`, `session/load`, `session/resume` and `session/fork`, with what the row recorded, so a reopened session's gauge is not empty until its first reply. Emitted only once the window is known.
- The `session/prompt` *response* additionally carries `usage`: what that turn spent, as the protocol defines it, in `totalTokens` / `inputTokens` / `outputTokens` / `cachedReadTokens` / `cachedWriteTokens`, a sub-agent's and a compaction's spend inside the turn included. This is the turn's cost, not the gauge: `usage_update` answers "how full is the window", `usage` answers "what did this turn cost". A local command such as `/status` spends nothing and says so. `thoughtTokens` is omitted because Meka doesn't meter reasoning separately from output.

The response carries a final `stopReason`:

| `stopReason` | Meaning |
|--------------|---------|
| `end_turn` | The agent finished cleanly, or its last reply stopped for a reason Meka has no class for. |
| `max_tokens` | The last reply was cut at the model's output limit or its context window. The assistant message may be truncated. |
| `cancelled` | `session/cancel` interrupted the turn, or the client answered an approval prompt `cancelled`, including the case where the stop caused an error in an underlying operation: a turn that fails after Meka stopped it for the client surfaces as `cancelled` rather than a generic JSON-RPC error. |
| `refusal` | The model declined to comply (Claude `stop_reason: "refusal"` and the OpenAI equivalent), or a provider's content filter stopped the reply. The assistant message holds the model's words, when it wrote any, and what the provider said about why follows as a warning notice, live and on a `session/load` replay. |

## Permission levels

Meka's `Permission` levels map 1:1 to ACP `SessionMode` ids:

| Permission | Mode id | Display name | Description |
|------------|---------|--------------|-------------|
| `None` | `none` | None | No tools available. |
| `Read` | `read` | Read | File reads and searches only. No writes, no shell. |
| `Workspace` | `workspace` | Workspace | Writes confined to the workspace roots. |
| `Unrestricted` | `unrestricted` | Unrestricted | Writes and shell commands reach anywhere on the machine. |

The full picker is advertised on every session-creation response (`NewSessionResponse.modes`, `LoadSessionResponse.modes`, `ResumeSessionResponse.modes`, `ForkSessionResponse.modes`) but only the levels in `[permissions].enabled` from your `config.toml` are listed; picking a disabled level would just error.

The same picker is also advertised as a `configOptions` entry, so a client that reads either field
gets it; see below.

With the `approvals` config option on, a tool call above the active level triggers a `session/request_permission` round-trip instead of a refusal. Clients render four options:

- **Allow**: run this call only.
- **Always allow any `<tool_name>`**: run this call and skip the prompt for that tool for the rest of the session.
- **Deny**: refuse this call only.
- **Always deny any `<tool_name>`**: refuse this call and every subsequent call to that tool.

The sticky options name the tool because that is exactly their scope: the decision is keyed on the tool name and takes no account of arguments. The prompt's title is `<tool_name> <primary argument>`, the tool's name and the argument the indicator shows (for `shell_execute`, the command alone, as on the tool call), behind `Sub-agent <id prefix>: ` when a sub-agent asks, so for a shell command you are reading one specific command line while the sticky option covers *every* shell command the agent runs afterwards. If you want per-command control, use **Allow** and keep answering. The request's `rawInput`, and a fenced `json` content block beside the title, carry every argument the call was made with, so a client that renders either shows what is being written and not only where. The title and the fenced block carry the model's text without its control characters (newlines and tabs aside) and without bidi overrides, so what you approve reads as what runs; `rawInput` carries it as it is. The request names the call's card. A call the editor has not been shown opens one first: a compaction checkpoint's call opens the card the call's end completes with its result, and a sub-agent's call, which the editor never sees, opens a card of the prompt's own that closes with the answer as the screen says it (`file_write allowed`), leaving the `agent_spawn` call as it was.

Sticky decisions live in Meka's process memory with the open session, cover the session's sub-agents too, and reset on `session/close` and when the session is let go for idleness.

Answering the prompt `cancelled` stops the turn, as the protocol defines that outcome; **Deny** refuses the one call and lets the turn go on. So does an answer that is a JSON-RPC error, or a result Meka cannot read (an outcome a newer protocol defines): neither is consent, and the editor that gave it is still there for the next prompt.

A prompt left unanswered for 30 minutes is denied, and the turn carries on; the HTTP API's `approval.requested` event has the same 30 minutes. This is a backstop against a client that is connected but will never reply (an editor whose UI thread has wedged, or a harness that speaks ACP without implementing prompts), not a deadline on you: `session/cancel` already resolves a prompt the moment you stop the turn, and without the backstop a client that does neither holds the turn open indefinitely. Denying rather than allowing on expiry is deliberate: an unanswered prompt is not consent.

## Session config options

Every session-creation response also carries `configOptions`, a list of options a client can
render and change with `session/set_config_option`. Meka advertises three, four where a
[project](./projects.md) exists, in this order:

| `configId` | Kind | Category | Values | Meaning |
|------------|------|----------|--------|---------|
| `permission` | select | `mode` | The ids in `[permissions].enabled` | The same picker as `modes`, so it sits beside the one below |
| `profile` | select | `model` | The profile names in your `config.toml` | The profile this session runs on |
| `project` | select | none | `""` (shown as "No project"), then every project's name | The project this session is on, whose memories it sees beside the global ones; offered only when a project exists, and read from the store at every update, so one added while the editor runs is offered next |
| `approvals` | boolean | `mode` | `true` / `false` | Whether a call above the level is put to you for approval rather than refused; see [Permissions](./permissions.md#approvals) |

`approvals` takes the protocol's boolean value, `"type": "boolean", "value": true` beside `configId`
in the `session/set_config_option` params, where the two pickers take a bare `value` id and no
`type`. A new session starts with
`[permissions].approvals` from the config file; `session/load` and `session/resume` restore what the
session recorded, since the switch is written to the session row like the level.

`permission` is deliberately advertised twice, once here and once in the legacy `modes` field. A
client that only understands `modes` keeps the picker it has; one that reads `configOptions` gets
permission and profile adjacent rather than in two unrelated menus. Setting it through either route
does the same thing, and neither picker is left stale: `session/set_mode` pushes a
`current_mode_update` and a `config_option_update`, while `session/set_config_option` pushes a
`current_mode_update` and returns the whole refreshed list in its response.

A session whose recorded profile has since left `config.toml` cannot be loaded at all:
`session/load` fails as it opens the session, so there is no open session for
`session/set_config_option` to change. Restore the profile in `config.toml`, or move the session
with `meka -r <id> --profile <name>` from a shell, and load it again.

Changing `profile` rewrites the session's row, so it holds for every later turn and for a resume
from any surface, not just for this connection. This is the same change `/profile` makes in the
screen and `PATCH /v1/sessions/{id}` makes over HTTP. Switching mid-conversation is allowed and is
your call: from the next turn each request carries what the conversation holds that its protocol
has a place for ([what a switch carries](./sessions.md#what-a-profile-switch-carries)).

Changing `project` rewrites the row the same way, and the next turn's context restates the
memories the session now sees; a new session is on no project, and a name no project has is
refused without moving the row.

While a turn is in flight either switch is refused with `InvalidParams` (`cannot switch profile while a
turn is in flight; cancel it first`, or `project`), the answer a second `session/prompt` gets, and
nothing is written. Reasoning effort is deliberately not offered: which tiers a
model accepts is a fact about the provider's system, and a fixed dropdown would be Meka asserting
it. It stays on the profile.

## Slash commands

Two kinds of slash command are advertised through `session/update: available_commands_update` (after `session/new` / `session/load` / `session/resume` / `session/fork`, and refreshed at the top of every `session/prompt` so a skill installed mid-session shows up without a reconnect):

- **Built-in local commands**: `/status` (the permission level, then the screen's block: session id, profile, model, context usage, effort, thinking, compaction count, cumulative tokens), `/mcp` (configured MCP servers and their connection status), `/usage` (the account's rate-limit windows, subscription backends only), `/task` and `/schedule` (the session's [background tasks](./background.md#managing-tasks) and [schedules](./scheduling.md)), and `/compact`, `/rewind` and `/export`, the session's edits (see [Sessions](./sessions.md)). They render text back as an `agent_message_chunk`, a paragraph of its own with a blank line on each side, and end the turn immediately, with no model call; `/compact` alone runs a compaction, which is shown as an automatic one is and calls the model for its summary. They are answered while a turn runs too, whoever opened it, in the middle of the reply that turn is streaming when it is, but for the three edits, which wait for the session to be idle and are refused with `InvalidParams` naming what was asked (`cannot rewind the conversation while a turn is in flight; cancel it first`).
- **Skills** (see [Skills](./skills.md)): each installed skill is a top-level command carrying a free-form input hint (`"additional context (optional)"`). `[skills] enabled = false` keeps skills from the model alone, so the palette lists them and `/<name>` invokes one either way.

`/status`, `/mcp`, `/usage` and `/export` take no words. `/task` and `/schedule` take the words their input hint shows, `[show|cancel <id>]`, `/compact` its instructions and `/rewind` a count:

| Prompt | Answers |
|---|---|
| `/task` | The session's tasks, in `meka task list`'s table without its `Session` column, or `No background tasks.` |
| `/task show <id>` | One task in full, as `meka task show` prints it |
| `/task cancel <id>` | `Canceling 1 background task`, or `Background task <id> had already finished.` |
| `/task cancel all` | `Canceling N background tasks`, or `No running background tasks.`; `--all` works too |
| `/schedule` | The session's schedules, in `meka schedule list`'s table without its `Session` column, or `No schedules.` |
| `/schedule show <id>` | One schedule in full, as `meka schedule show` prints it |
| `/schedule cancel <id>` | `Canceled schedule <id>` |
| `/compact [instructions]` | The compaction, shown as an automatic one is; the prompt answers `end_turn` with its spend once it has ended |
| `/rewind [N]` | `Rewound N turns`, the last turn when bare; a load says the same line where the rewind was |
| `/export` | `Exported session to <path>`: the transcript as Markdown in `session-<id>.md` in the session's directory |

A listing or a schedule or task in full comes in a fenced code block; what a cancel did is one plain line. An id is a unique prefix among this session's tasks or schedules alone, so another session's is never shown or canceled; one that names none, or several, is the prompt's error (`InvalidParams`, `no background task '<id>'`). A shape is whole words: `show` or `cancel` and exactly one word more. Any other words after a command, `/usage looks wrong, why?` or `/task what is running?`, go to the model as typed. A local command sent with an image is refused with `InvalidParams`, since nothing would read the image.

Every word after `/compact` is what the summary is to keep in mind. A cancel during `/compact` ends its checkpoint and the summary is still made; the prompt answers `cancelled`, as every canceled prompt does. `/rewind` with a word that is no count of 1 or more, or more turns than the conversation holds, is refused with `InvalidParams` in the screen's words; two words or more after it go to the model. An editor cannot take back what it shows, so the turns a rewind dropped stay on its screen until it loads the session again.

When the user picks one from the palette, the client typically inserts `/<name> ` and lets the user type extra context. Meka parses the prompt as follows:

- A built-in local command (`/status`, `/mcp`, `/usage`, `/task`, `/schedule`, `/compact`, `/rewind`, `/export`): handled agent-side, output streamed back, turn ends with no model call but a `/compact`'s own. Checked first, so a skill can't shadow a built-in: a skill named after one is dropped from the palette, and `/<name>` runs Meka's command.
- Plain text (no leading slash): passes through to the model unchanged.
- `/<skill-name>` matching an installed skill: loads the skill body via the same path as the screen's `/skill` command and prepends any extra context the user typed.
- Slash with a syntactically valid but unknown skill name (`/nonexistent`): passes through to the model unchanged, with a `debug` log. The filter false-positives on pasted text like `/usr local lib`, so a miss is read as "not a skill invocation after all" and the model can say it does not know the command. Only a skill that exists but cannot be read is an error (`InternalError`).
- Slash with content that isn't a valid skill identifier (`/etc/hosts`, `//comment`): passes through to the model unchanged, so pasted paths and code comments don't get intercepted.

## Sub-agents

`agent_spawn` and skill-based delegation produce a sub-agent. The sub-agent's own output isn't streamed to the client (its final report flows back through the parent's `tool_call_update`), but its permission prompts forward through the parent's connection, and so do its `fs/*` requests with [`[acp].client_filesystem`](../configuration/config-file.md#acp) on, so the editor's apply-diff UI then sees a sub-agent's writes the same as the root agent's. A forwarded prompt opens a card of its own; see [Permission levels](#permission-levels).

Meka does not implement ACP's sub-agent sessions, an unstable [RFD](https://agentclientprotocol.com/rfds/subagents), so a sub-agent is one tool call, and its progress is that call's content. While it runs, each tool call it starts is appended to a rolling list (the last 20) and pushed as a `tool_call_update` on the parent's `agent_spawn` call, so a long delegated task shows what it is currently doing instead of an opaque spinner. A sub-agent started with `background: true` shows nothing there, its call having returned. The whole list is resent on each update because clients replace a tool call's content rather than appending to it. A nested sub-agent's list is not forwarded further up: it already appears as an `agent_spawn` line in its parent's list, and two writers on one tool call's content would overwrite each other.

## Multi-root workspaces

An editor whose workspace holds several folders (Zed's Add Folder to Project) sends the first as `cwd` and the rest as `additionalDirectories`. Clients only send them when the agent advertises `sessionCapabilities.additionalDirectories`, so before Meka advertised it every folder but the first was silently dropped and the agent would report files in them as missing.

What the extra roots do and don't change:

- **Search sweeps all of them.** `file_find` and `file_search` walk every root when you don't pass an explicit `path`. The 60-second walk budget is shared across the whole call, not granted per root, so a four-folder workspace doesn't get a four-minute ceiling. Passing `path` searches exactly that tree, as before.
- **A truncated `file_search` says which roots it skipped.** Roots are walked in order starting from `cwd`, so a busy `cwd` can fill the 100-match cap before later roots are reached. When that happens the output names how many roots went unsearched, rather than leaving their absence to read as "nothing there". Pass `path` to search one directly, or `scratchpad` to lift the cap. `file_find` is unaffected: its cap bounds only what it prints, so it still counts matches across every root.
- **Overlapping roots are collapsed.** A root nested inside another (or a repeat of `cwd`) is dropped, so its tree isn't walked twice and its files aren't reported twice. Symlinked duplicates aren't detected.
- **The model is told they exist.** Each root is named in the per-turn environment context, alongside the working directory.
- **Relative paths still resolve against `cwd` only.** This is what the spec requires: `cwd` "remains the base for relative paths". Use an absolute path to reach a file in another root.
- **The shell still runs in `cwd`.** `shell_execute` is unaffected.
- **A stale root is skipped, not fatal.** A root that no longer exists is passed over so the other roots can still answer; `file_search` reports "does not exist" only when *no* root existed. Root paths are escaped before they reach the glob engine, so a folder named `2024*` or `notes[1]` matches literally instead of widening the search.

Every entry must be an existing directory, and is recorded in its canonical spelling (symlinks resolved), as `cwd` is. A relative path, a missing directory, a file, and a directory the sandbox masks (`/tmp`, `/run`, the runtime directory, the filesystem root, Meka's own directories) are refused with `InvalidParams` on `session/new`, `session/load`, `session/resume` and `session/fork`, which names every entry that fails. The directories the `meka acp` command line adds keep their own rule; see [CLI options](../configuration/cli-options.md#--additional-workspace-directory-dir).

The list is persisted and reported back on `session/list` as `SessionInfo.additionalDirectories`, which is how a client rebuilds the workspace shape when you pick a session out of its history. `session/load` and `session/resume` carry the *complete resulting* list, so they replace what was stored rather than merging: reopening a session from a window that no longer has the second folder correctly narrows it, and an empty list clears the roots.

## Forking

`session/fork` branches a copy off a persisted session: the new session starts with the source's full conversation and continues from there, while the source stays open and unchanged. It's the protocol's way to explore a direction, or run something like a summary, without writing into the conversation the user is looking at.

The request is a session-*creation* request, not a row copy: it carries its own `cwd` and `additionalDirectories`, and Meka applies those to the fork rather than inheriting the source's. `mcpServers` is ignored, as on `session/new`. The response returns the new `sessionId` and the current `SessionMode` state, and the fork is registered as active immediately, so it can be prompted without a further `session/load` or `session/resume`.

There is no replay: unlike `session/load`, forking emits no `session/update` stream for the copied history, since a client that just forked already has the transcript rendered.

Sub-agent child transcripts are not copied, and a fork of an ordinary session records no link back
to its source. `session/fork` answers `InvalidParams` for a sub-agent's own id: the copy would be a
sibling under the same parent and could not be driven, so the answer points at `agent_followup`
from the parent instead. It answers `InvalidParams` for
a source with a prompt in flight too, as a second `session/prompt` does, and for a source another
Meka process has open: either copy would end on a prompt nothing answered. See
[Forking a session](./sessions.md#forking-a-session) for the full semantics.

This method is marked **unstable** in the protocol: it is not part of the spec yet and may change or be removed. Zed does not currently call it.

## Known limitations

- **A reopened session's file diffs are code blocks.** A session reopened with `session/load` shows a file edit's change as a unified diff in a `diff` code block rather than the protocol's `diff`, which the live run sends: a result records its change as numbered hunks, not as the two texts the protocol's `diff` carries. The on-disk content is unaffected.
- **Calls of one round under one id.** A provider that gives two calls of one round the same id, or none, has an approval prompt or a command's live output for either shown on the first one's card, and two such sub-agents' activity on the first one's card too; each result reaches its own.
- **`terminal/*` is never used**: Meka owns every process it spawns, so no command runs in the client's terminal. Output streams into the tool call instead, as an agent-owned terminal where the client advertises `_meta.terminal_output` and a `console` block otherwise. See [Shell commands stay inside Meka](#shell-commands-stay-inside-meka).
- **Image `file_read`**: stays local with `[acp].client_filesystem` on too. The `fs/read_text_file` request carries only text, so there's no protocol surface to delegate it. A regex `file_read` fetches the whole document through the delegate and filters it locally.
- **`audio` prompts**: not supported; `audio` content blocks produce `InvalidParams`.
- **No client-side model gate for images**: when `vision` is on, Meka forwards images to whatever model the profile names; a non-vision model returns a provider error rather than Meka refusing up front. Set `vision = false` for text-only endpoints.
