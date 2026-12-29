# Tools overview

Tools are the actions that the agent can perform on your behalf. The LLM decides which tools to call based on your instructions.

## Available tools

| Tool | Permission | Description |
|------|-----------|-------------|
| [`file_read`](./file-operations.md#file_read) | Read | Read file contents |
| [`file_edit`](./file-operations.md#file_edit) | Workspace | Make string replacements in a file |
| [`file_write`](./file-operations.md#file_write) | Workspace | Create or overwrite a file |
| [`file_find`](./search.md#file_find) | Read | Find files by glob pattern |
| [`file_search`](./search.md#file_search) | Read | Search file contents with regex |
| [`web_fetch`](./web.md#web_fetch) | Read | Fetch a web page as markdown |
| [`shell_execute`](./shell.md#shell_execute) | Read | Run a shell command (see the note below) |
| [`checklist_add`](../usage/checklist.md) | Read | Add items the turn has to finish |
| [`checklist_edit`](../usage/checklist.md) | Read | Change one item by id |
| [`checklist_read`](../usage/checklist.md) | Read | Read the checklist |
| [`agent_spawn`](./overview.md#agent_spawn) | Read | Delegate tasks to a sub-agent |
| [`agent_list`](./overview.md#agent_list--agent_followup--agent_steer--agent_delete) | Read | List the sub-agents this session spawned |
| [`agent_followup`](./overview.md#agent_list--agent_followup--agent_steer--agent_delete) | Read | Ask a sub-agent another question |
| [`agent_steer`](./overview.md#agent_list--agent_followup--agent_steer--agent_delete) | Read | Send a sub-agent a message without waiting for it |
| [`agent_delete`](./overview.md#agent_list--agent_followup--agent_steer--agent_delete) | Read | Discard a sub-agent and its records |
| [`scratchpad_write`](./scratchpad.md#scratchpad_write) | Read | Store content in the scratchpad |
| [`scratchpad_read`](./scratchpad.md#scratchpad_read) | Read | Read a scratchpad entry |
| [`scratchpad_edit`](./scratchpad.md#scratchpad_edit) | Read | Edit a scratchpad entry |
| [`scratchpad_list`](./scratchpad.md#scratchpad_list) | Read | List scratchpad entries |
| [`scratchpad_delete`](./scratchpad.md#scratchpad_delete) | Read | Delete a scratchpad entry |
| [`scratchpad_merge`](./scratchpad.md#scratchpad_merge) | Read | Combine several scratchpad entries into one |
| [`scratchpad_rename`](./scratchpad.md#scratchpad_rename) | Read | Rename a scratchpad entry |
| [`scratchpad_load_file`](./scratchpad.md#scratchpad_load_file) | Read | Load a file into the scratchpad |
| [`scratchpad_save_file`](./scratchpad.md#scratchpad_save_file) | Workspace | Write a scratchpad entry out to a path |
| [`skill_read`](./overview.md#the-skill_-tools) | Read | Load a named skill's instructions |
| [`skill_search`](./overview.md#the-skill_-tools) | Read | Regex over the full text of every skill |
| [`skill_write`](./overview.md#the-skill_-tools) | Read | Create or update a skill |
| [`skill_edit`](./overview.md#the-skill_-tools) | Read | Replace an exact string in a skill's body |
| [`skill_delete`](./overview.md#the-skill_-tools) | Read | Delete a skill and its directory |
| [`memory_write`](../usage/memory.md) | Read | Save a durable note that outlives the session |
| [`memory_edit`](../usage/memory.md) | Read | Replace an exact string in a memory's body |
| [`memory_read`](../usage/memory.md) | Read | Read a saved memory, paging long bodies |
| [`memory_search`](../usage/memory.md) | Read | Ranked full-text search over every memory |
| [`memory_delete`](../usage/memory.md) | Read | Delete a saved memory |
| [`image_render`](./overview.md#image_render) | Read | View an image from in-memory base64 or scratchpad |
| [`context_check`](./overview.md#context_check--context_compact) | Read | Measure the context window live: occupancy, headroom, compaction count |
| [`context_compact`](./overview.md#context_check--context_compact) | Read | Ask for a compaction before the next step of this turn |
| [`context_replace`](./overview.md#context_check--context_compact) | Read | Submit a checkpoint's summary; refused outside a checkpoint |
| [`conversation_search`](./overview.md#conversation_search--conversation_read) | Read | Search the full conversation history, including compacted turns |
| [`conversation_read`](./overview.md#conversation_search--conversation_read) | Read | Read conversation turns by index |
| [`session_list`](./overview.md#session_list--session_search) | Read | List the sessions the agent may read |
| [`session_search`](./overview.md#session_list--session_search) | Read | Find a readable session by what was said in it |
| [`schedule_create`](../usage/scheduling.md) | Read | Schedule a prompt for this session |
| [`schedule_list`](../usage/scheduling.md) | Read | List this session's schedules |
| [`schedule_cancel`](../usage/scheduling.md) | Read | Cancel a schedule |
| [`task_list`](../usage/background.md) | Read | List this session's background tasks |
| [`task_cancel`](../usage/background.md) | Read | Stop a running background task |
| [`tool_call`](./overview.md#deferred-tools) | Read | Call a deferred tool by name, on a profile whose `deferred_tools` is `indirect` |
| [`tool_load`](./overview.md#deferred-tools) | Read | Fetch the full schema of a deferred tool, one name or up to ten |
| [`tool_search`](./overview.md#deferred-tools) | Read | Find a tool by keyword across names and descriptions, deferred ones included |

The `schedule_*` tools require [`[schedule] enabled`](../configuration/config-file.md#schedule) (on by default), the `memory_*` tools require [`[memory] enabled`](../configuration/config-file.md#memory) (on by default), and the `task_*` tools require [`[background] enabled`](../configuration/config-file.md#background) (off by default). `skill_write` and `skill_delete` require [`[skills] agent_managed`](../configuration/config-file.md#skills) (off by default) and are never given to a sub-agent. A disabled subsystem registers no tools at all, rather than shipping schemas that could only fail.

## Permission requirements

Tools are grouped by the minimum permission level required:

**Read permission** (available at `read` and above):
- `file_read`, `file_find`, `file_search`, `web_fetch`
- `shell_execute` (sandboxed, filesystem write-protected)
- `checklist_add`, `checklist_edit`, `checklist_read`, `agent_spawn`, `agent_list`, `agent_followup`, `agent_steer`, `agent_delete`, `image_render`
- All skill tools, including `skill_write`, `skill_edit` and `skill_delete` when they are enabled: like memory,
  skills live in Meka's own config directory, not your working tree
- `conversation_search`, `conversation_read`, `session_list`, `session_search`, `context_check`, `context_compact`, `context_replace`
- Every scratchpad tool except `scratchpad_save_file`, which writes to a path you name and so sits at `workspace` with `file_write`
- All memory tools. Writing a memory needs only read permission: memories live in the store,
  which is Meka's own, not your working tree.

**Workspace permission** (available at `workspace` and above; writes are confined to the workspace at `workspace`):
- `file_edit`, `file_write`, `scratchpad_save_file`

`shell_execute` is not in that list: it asks for `read` when a sandbox backend is available and `unrestricted` when none is, so it is reachable at `read` and confined by the *level*, not by its own requirement.

With [approvals](../usage/permissions.md#approvals) on, a call above the level is put to you instead of refused. An approved call still runs at the session's level: an approved `shell_execute` at `read` runs in the read-only sandbox, and an approved `file_write` lands only under the workspace roots. Raise the level when an approved call needs more reach.

At **none**, no tools are available. The agent can only respond with text.

## Filtering built-in tools

Any built-in can be allow-listed, blocked, or have its required permission overridden via the `[tools]` table in `config.toml`. See [`[tools]`: built-in tool filters](../configuration/config-file.md#tools-built-in-tool-filters). Run `meka tool list` to see every built-in with its effective permission and current status, and `meka tool show <name>` for one tool's whole description and parameter schema as the model receives them.

## How a built-in reads its arguments

Every string argument is read by one rule. A blank string, empty or whitespace alone, is the argument left out: omitted for an optional one, missing for a required one, which the tool refuses by name. A value of another type where a string is expected is refused the same way. The only fields that keep a blank are the ones where an empty string is itself the value: the replacement an edit makes in `file_edit`, `memory_edit` and `scratchpad_edit`, the content of `file_write`, `scratchpad_write` and `scratchpad_edit`, the `body` of `memory_write` and `skill_write`, and `source` and `expires` on `memory_write`, where `""` clears the source and lifts the expiry. A list argument takes a list, or one bare string as a one-entry list; a blank entry is dropped, an entry of another type is refused, and an empty list is an empty list. A true-or-false argument takes `true` or `false`; anything else, the string `"true"` included, is refused by name rather than read as false. A number argument takes an integer, `2.0` included; a quoted number, a fraction, or a negative where a count is asked for is refused by name rather than replaced by the default. An object argument, `web_fetch`'s `headers`, `mcp_prompt_get`'s `arguments` or `tool_call`'s `arguments`, takes an object, and `headers` an object of strings; anything else, the object spelled as a JSON string included, is refused by name rather than left off the call.

## MCP tools

When [MCP servers](../configuration/config-file.md#mcpservers) are configured, their tools are registered under a namespaced name of the form `mcp__<server>__<tool>` (e.g. `mcp__notion__notion-search`). The `mcp__` prefix matches [Claude Code](https://github.com/anthropics/claude-code)'s convention and keeps MCP tools from colliding with built-in names. They appear in the per-turn context catalog alongside the built-ins, with their resolved permission level annotated inline, and are called the same way. A name longer than the serving wire accepts (128 bytes on the Claude, Responses and Interactions wires, 64 on Chat Completions and on `google-ai-subscription`, or the account's [`max_tool_name_bytes`](../configuration/config-file.md#max_tool_name_bytes) on an endpoint that holds names to less) reaches the model cut to fit, as its head, `_` and twelve hex digits of the whole name's SHA-256, and a call under it runs the tool by its whole name; everywhere Meka records or shows a tool, the name is whole.

Meka also exposes seven built-in **MCP meta-tools** for browsing server-side resources and prompts. All are deferred by default; `tool_search` finds them, and `tool_load` with the exact name makes the schema available on the next model request within the same turn. A session on a `claude-subscription` profile has none of them: that endpoint rejects any tool named `mcp_<x>`, so they leave the request and the catalog there, and a load or a call of one says so. They return the moment the session moves to another profile:

| Tool | Permission | Description |
|------|-----------|-------------|
| `mcp_resource_list` | Read | List resources a server exposes |
| `mcp_resource_read` | Read | Read a server resource by URI |
| `mcp_prompt_list` | Read | List server-defined prompts |
| `mcp_prompt_get` | Read | Render a server prompt with arguments |
| `mcp_resource_subscribe` | Read | Receive change notifications for a resource |
| `mcp_resource_unsubscribe` | Read | End the session's own subscription to a resource |
| `mcp_resource_updates_list` | Read | Inspect the latest recorded resource updates |

## Deferred tools

Most MCP tools are **deferred**: they are registered and listed under `[Tool discovery]` in the per-turn context, but their JSON schemas are withheld from the request until the agent calls `tool_load`. A large server can advertise fifty tools with multi-kilobyte schemas, and shipping all of them on every turn costs more than it returns.

Which tools are deferred is the `deferral` setting, for the install ([`[mcp].deferral`](../configuration/config-file.md#mcp-top-level-table)) or [per server](../configuration/config-file.md#mcpservers): `deferred` (the default), `eager` (every tool of the server declared from the first request) or `hidden` (a tool that would be deferred is not registered at all: not in the catalog, the request or the context gauge). A name in a server's `eager_load_tools` ships eager under every value, and the MCP meta-tools above follow the install's setting. `meka mcp tools <name>` shows how each tool ships. When nothing is left deferred, `tool_load`, `tool_search` and `tool_call` leave the request, and `[Tool discovery]` with them.

The listing is bounded, like the skills and memory indexes. Every deferred tool appears under its server with the permission level it requires. A one-line summary rides along while the whole section fits 8 KB; past that every entry keeps its name and loses its summary, and past 200 names the section stops and counts what it left out. Each server heading carries its tool count in every tier and headings are kept while they fit, so a server whose entries were cut is still named with its size; past that, the count line says how many groups are not listed at all.

The trade-off is that until a tool is loaded, the agent sees at most its name and a summary clipped to 250 characters. **Anything past that clip is invisible**, including optional parameters, and a summary that was clipped ends in `…`.

So a deferred tool is called only after it is loaded:

- A call of a deferred tool the agent has not loaded is **refused**, with the tool to load it by: `tool_load`, or `tool_search` with the name in `names` where the endpoint's own search item loads. The agent has only the clipped summary to guess the arguments from and the provider no schema to type them by, so the call would be a guess. A load in the same message as the call does not count: the call was written before the schema was read.
- A deferred tool the agent has **no tool to load** is **withheld**: no request carries it, no listing or search offers it, and a call of it is answered as a call of an unknown tool. That is what a `[tools]` list or a sub-agent's scope does that leaves out the tool that loads: `tool_load`, or `tool_search` where the endpoint's own search item loads. On a Claude profile under `native` either of the two will do, since a search there loads what it finds. The exception is a deferred tool a sub-agent's `allow_tools` names and its parent can reach: the worker is meant to have it, so it is declared with its schema from the first request and called by its own name. A parent that can load only by asking you gives a worker a tool that loads only where a call of it would ask you too, and likewise a deferred tool it names, unless that tool was declared to the parent from the start. A parent with no tool to load that it may call, whether on its own or by asking you, can give a worker neither a tool that loads nor any deferred tool but one declared to it from the start, named or not, and whenever the tool's server connects.

`tool_search` finds a tool by keyword across every registered tool's name and full description, deferred ones included. Matching is forgiving: a word in the name outranks one in the description, a whole word outranks a substring, and a near miss (`xerfs` for `xrefs`) still counts. Under `append` and `indirect` each result carries the tool's summary, whether it is deferred, and whether the session's current permission level and approvals switch allow a call, by the same rule dispatch applies, so the agent never loads a tool only to find the call refused at that door; under `native` a search that finds a deferred tool loads it, and answers with the loaded tools alone. A tool's own refusals once called (a shell with no sandbox at `workspace`, a path outside the roots) depend on the arguments and are not predicted. Up to ten results are shown, which is one `tool_load` batch.

`tool_load` takes one name or an array of up to ten, so a task needing several tools off one server costs one round trip. Under `append` a batch loads the names that resolve and says which did not; under `native` and `indirect` it loads all of them or none, so a name that resolves to nothing, or a batch past ten, fails the call and loads nothing. Each loaded schema is headed by the same line on whether the level allows a call, and a name that matches nothing is answered with the nearest registered names or, failing that, the keyword matches for the word:

```text
tool_load({"name": ["mcp__notion__search", "mcp__notion__fetch"]})
```

Sub-agents see the same picture: a worker's system prompt carries the identical `[Tool discovery]` section over its own registry (the servers' tools its parent holds, minus whatever [`[subagents]`](../configuration/config-file.md#subagents) and `agent_spawn` deny), and it has `tool_search`, `tool_load` and `tool_call` like the root. A worker whose scope withholds the tool that loads has no such section: of the deferred tools its parent can reach it gets the ones its `allow_tools` names, declared with their schemas, and no others.

`tool_call` is how a loaded tool is called on a profile whose [`deferred_tools`](../configuration/config-file.md#deferred_tools) is `indirect`, where no deferred tool ever joins the `tools` array. It takes the tool's exact `name` and its `arguments`, an object the tool's schema defines; `background` and `scratchpad`, where the tool takes them, go inside `arguments` as they would sit in a direct call, and a call that carries any key beside `name` and `arguments` is refused, naming the key, since the tool would otherwise run without it:

```text
tool_call({"name": "mcp__notion__fetch", "arguments": {"url": "https://www.notion.so/..."}})
```

The call runs as the tool it names: that tool's permission level decides it, an approval prompt asks about that tool, and a background task is listed under its name, while the conversation and every screen show the `tool_call` the model made. It calls deferred tools only: a tool that is not deferred is called by its own name, and `tool_call` refuses one. The reverse holds on an `indirect` profile: a deferred tool called by its own name is refused, naming `tool_call`, because no request declares its schema and a provider then passes the arguments untyped, a number or a list as a string. A `tool_call` of a tool the agent has not loaded is refused like any other call of it, and one refusal says both steps to a call that skipped both. It is in the request only on an `indirect` profile while something is deferred, and `[tools]` and a sub-agent's lists allow or deny it by name like any built-in; where it is denied a deferred tool has no other way to be called, so once loaded a call by its own name runs, with its arguments as the provider passes them. Its own permission level decides nothing: a call runs at the named tool's level, so a [`tool_permissions`](../configuration/config-file.md#tools-built-in-tool-filters) entry for `tool_call` does not gate what it calls. On a profile that is not `indirect` it is not in the request, `tool_search` does not find it, `tool_load` says to call a loaded tool by its own name, and a call of it is refused the same way, naming the tool to call: a provider passes the arguments of a call no request declares untyped, as a string as often as not. `tool_load` is treated alike on a profile whose endpoint's own search item loads: it is not in the request, and a call of it is refused, naming `tool_search`.

Tools listed in a server's [`eager_load_tools`](../configuration/config-file.md#mcpservers) skip all of this: their schemas ship from turn 1. Use it for tools whose optional parameters matter and that the agent reaches for constantly.

**What a load costs** depends on the profile's [`deferred_tools`](../configuration/config-file.md#deferred_tools) strategy. Under `append`, a loaded schema joins the `tools` array, which heads the cached prefix on every wire, so the request after a load rewrites the cache once, at the size of the context at that moment; `eager` trades that for the schemas in the prefix from the first request, the better deal for a server whose tools are called on most turns. Under `native`, the default on the official Anthropic and OpenAI endpoints, on `gemini-interactions` without a `base_url` and on the Claude and ChatGPT subscriptions, the array never changes and a tool is loaded where the conversation stands, so a load rewrites nothing. On the Anthropic and OpenAI backends every deferred tool is declared from the first request with `defer_loading`, and `tool_load` and `tool_search` answer with references the endpoint expands in place. Such an answer is the definitions and nothing else, because the endpoint rejects text beside a reference: the permission line comes with the call instead, and a batch with a name that resolves to nothing loads nothing and says which. On `openai-responses` and `chatgpt-subscription` `tool_search` is declared as the endpoint's own search item and `tool_load` is not used: a `query` finds, and `names` loads by exact name; what the search says in words follows its result as text, since the item itself carries only definitions. On `gemini-interactions` `tool_search` is declared as the endpoint's own search item the same way and no deferred tool is declared: a load is answered with the tools' declarations, which makes them callable with the array as it was. Under `native` a keyword search is a load too: every deferred tool among the results it returns, up to ten, is loaded with the answer. The item is `tool_search` under another shape, so a `[tools]` list or a sub-agent's scope that withholds `tool_search` withholds the item, and with it the deferred tools. Under `indirect`, which every backend takes, the array never changes either and no deferred tool is declared at all: `tool_load` answers with the schema as text, as under `append`, and the agent calls the tool through `tool_call`. The schema then costs the window what its text costs in the conversation, and nothing in the prefix; that text is the schema, so a load's answer stays whole there however large, never cut to a preview or saved to a scratchpad entry, and a batch of ten large schemas costs the window all ten. What it gives up is the declaration: a schema the model read binds a call less than one the endpoint declares, so check a model before relying on it for tools whose arguments must be exact. Under `native` and `indirect` a tool is loaded while the conversation the model is sent shows its schema in the form the profile reads. A load the summary of a compaction replaced is forgotten, the references or the schema text gone with that part of the window: the catalog still lists the tool as deferred, and the agent loads it again when it needs it. One in the rounds kept verbatim still counts. After a move to another profile a load counts only where that profile reads the form it was recorded in: `append` keeps every load, while text is no load under `native`, nor a reference under `indirect`, and a profile whose endpoint's own search item loads reads only what `tool_search` loaded. When a server renames or removes a tool the agent loaded, the tool's reference leaves the result it sat in while the others stay, and a result left with none names its tools in text.

A server that changes its tool list mid-session (`tools/list_changed`) rewrites the prefix once under `eager`, since every tool of it sits in the array; under `hidden` a new tool does not appear until the config names it; under `deferred` it joins the catalog in the context block, and the array too on a `native` profile that declares its deferred tools. Among the tools that are not deferred, and among the deferred ones a `native` profile declares, the servers' tools follow the built-in ones, sorted by name, so a tool that appears takes its place by name, and a listing that changes nothing (a reconnect, or a change notice that lists the same tools) rewrites nothing.

**When writing a tool description for a server Meka will consume**, put whatever a caller must know to use the tool correctly in the first two sentences. That may be all anyone ever sees.

## Background calls

With [`[background] enabled`](../configuration/config-file.md#background), the tools whose call can outlast a round gain an optional `background` parameter: `shell_execute`, `web_fetch`, `agent_spawn`, `agent_followup`, every MCP tool, and the MCP resource and prompt tools that ask the server. A call that sets it returns a task id immediately and delivers its result later, which is what makes a twenty-minute build affordable. Every other tool refuses it: its call takes milliseconds, or its effect is recorded in the result the call is answered with, as the checklist tools, `tool_load` and `tool_search` record theirs. A tool called through `tool_call` takes `background` inside `arguments`. See [Background tasks](../usage/background.md).

```text
shell_execute({"command": "cargo test --all", "background": true})
```

Like `scratchpad`, `background` is Meka's own: it is consumed by the agent loop and removed from the arguments before the tool, or a remote MCP server, ever sees it.

A tool that advertises `background` itself keeps it. Meka does not splice its own parameter over a name a tool already uses, and does not strip or interpret one either, so a server with a `background` color or a detach flag of its own receives the argument untouched and the call does not detach.

These two are also the only parameters Meka type-checks. A `background` that is not a boolean, or a `scratchpad` that is not a string, refuses the call and says what was expected, rather than being read as absent. Both decide what a call *does* rather than what it is called with, so ignoring a wrong type would silently turn a detached call into a blocking one, or drop output the agent asked to keep. A tool's own arguments are the tool's to validate: Meka reports a mismatch as an advisory on the result and lets the call through, since a remote server is the authority on what it accepts. `null` counts as absent for both, which is what models emit for an optional argument they are not using.

## Scratchpad parameter

A `scratchpad` string parameter saves a tool's output to the scratchpad under that name instead of returning it inline, so a large result stays out of the conversation. It redirects the tool's output alone: a refusal or an error stays inline, since the caller asked for the output and a sentence about the call is neither large nor sensitive; a command that exits non-zero is output, exit code included, and is saved.

```text
shell_execute({"command": "pdftotext doc.pdf -", "scratchpad": "pdf_text"})
```

It is honored on every tool, MCP servers included, but the `scratchpad_*` and `checklist_*` tools,
`context_replace`, `tool_load` and `tool_search`, whose result has to come back inline: the redirect
happens where the result is recorded, not inside the tool. Thirteen built-ins also *advertise* it in their schema, which is how the
model discovers it: `file_read`, `file_edit`, `file_write`, `file_find`, `file_search`,
`web_fetch`, `shell_execute`, `conversation_read`, `agent_spawn`, `agent_followup`
and the `checklist_*` tools, the last for uniformity alone, since the list is kept as state and nothing is redirected.

Three of those lift a cap when it is set, producing their full untruncated output: `file_find` (500
results), `file_search` (100 matches) and `web_fetch` (`limit`). An explicit `limit` on
`file_find` or `file_search` still applies.

## How tool calls work

1. The agent receives your instruction and decides which tools to call
2. For each tool call, Meka checks the current permission level
3. A call above the level is refused, or put to you for approval when approvals are on
4. If permitted, the tool executes and its output is fed back to the agent
5. The agent may make additional tool calls or respond with text
6. This loop continues until the agent has no more tool calls to make

Tool calls and their results are displayed in the terminal so you can see what the agent is doing.

## `checklist_add`, `checklist_edit`, `checklist_read`

The list of what the agent has committed to do, and the rule that a turn cannot end while an item on it is open. [Checklist](../usage/checklist.md) describes the rule, the nudge and the cap; the tools are:

- `checklist_add` appends `items`, each a text (added `pending`) or an object `{text, status}` with `status` `pending` or `in_progress`. Returns the ids assigned and the whole list. A text and a reason are kept as one line each.
- `checklist_edit` changes one item by `id`: `status` (`pending`, `in_progress`, `deferred`, `completed` or `canceled`), `reason` (required with `deferred` and `canceled`, refused otherwise), `task` (with `deferred` only: the background task the item waits on, by the id `task_list` shows; one that has already reported is refused, and a new `reason` drops a task not named again), or `text`. One wrong part refuses the whole call.
- `checklist_read` returns the list and takes no arguments.

Completed and canceled items leave the list; every call returns what remains, with the ids the next edit needs.

## `agent_spawn`

Spawns a sub-agent to perform research, analysis, or any other delegated task. The sub-agent gets its own private checklist (the `checklist_*` tools operate on the sub-agent's own state), runs silently (its tool calls are not surfaced to the terminal), and returns a single text report. Use this to keep exploratory or speculative work out of the main conversation context.

Multiple `agent_spawn` calls in one assistant turn run in parallel; useful when independent investigations can proceed concurrently.

**Recursion.** Sub-agents may themselves spawn further sub-agents, so an agent can orchestrate a team. Nesting is bounded by [`[subagents].max_depth`](../configuration/config-file.md#subagents) (default 3; at `1` a sub-agent cannot spawn, `0` disables `agent_spawn` entirely). Pass the optional `max_depth` parameter to tune how deep a given subtree may recurse; a built-in absolute cap always bounds real nesting so recursion can't run away.

**Permission.** By default a sub-agent inherits the parent's permission level. Pass the optional `permission` parameter (`none` / `read` / `workspace` / `unrestricted`) to run it at a *more restricted* level; a level above your own is refused by name, so a sub-agent can never be escalated above its parent. This lets an orchestrator hand untrusted or risky work to a read-only sub-agent while keeping its own level for the rest of the turn.

**Scope.** Three fields say where a sub-agent works and what it reaches. Leave all three out and it has your whole scope: your working directory, your additional workspace and readable directories, and your level.

- `working_directory`: where it works. Its shell starts there and its relative paths resolve there; writable at `workspace`, read-only at `read`. Relative to your working directory, and `"."` is your working directory. Naming it states the sub-agent's whole scope: this directory, the two lists below, and nothing else of yours. It is required beside either list, so a list never stands beside an unnamed directory.
- `additional_workspace_directories`: more of its workspace beyond the working directory, with the working directory's rights: writable at `workspace`, read-only at `read`, searched by default. Relative paths never resolve against them.
- `additional_readable_directories`: directories it may read beyond its workspace and never write, which a search covers only when named.

Every entry must be an existing directory within your reach: one you could write, for the working directory and the workspace list when the sub-agent writes, and one you can read otherwise. An entry outside your reach is refused in the same words whether or not it exists, so a sub-agent learns nothing about what lies beyond you; a missing entry inside it is told so. Every entry is judged, and one refusal names each that fails. A list beside `unrestricted`, asked for or inherited, is refused, since nothing is confined there. What adds nothing is merged rather than refused: a repeat, an empty list, a workspace entry inside the working directory, a readable entry inside the workspace, a directory named in both lists. Symlinks are resolved when the sub-agent is spawned, and the scope it holds is stated in canonical form.

A sub-agent with a stated scope reads its workspace, its additional readable directories and the system directories, and nothing else, whether or not your own reads are confined by [`[permissions].confine_reads`](../usage/permissions.md#the-read-boundary); it writes its workspace at `workspace` and nothing at `read`. A spawn turns read confinement on, never off: a parent whose reads are confined cannot hand a sub-agent reads anywhere.

The shapes, one spelling each:

```json
{"prompt": "..."}                                                                         like you: your whole scope, your level
{"prompt": "...", "permission": "read"}                                                   like you, read-only
{"prompt": "...", "working_directory": "/a"}                                              works in /a only
{"prompt": "...", "working_directory": "/a", "permission": "read"}                        reads /a only
{"prompt": "...", "working_directory": "/a", "additional_workspace_directories": ["/b"]}  writes /a and /b
{"prompt": "...", "working_directory": "/a", "additional_readable_directories": ["/b"]}   writes /a, reads /b
{"prompt": "...", "working_directory": ".", "additional_readable_directories": ["/b"]}    your directory and /b, nothing else of yours
{"prompt": "...", "working_directory": "/a/out", "additional_readable_directories": ["/a"]} reads /a, writes out
```

**What it reports.** The result opens with the sub-agent's id and the scope it holds, in the lines the environment block uses, and the report follows:

```
Agent: 3f2c…
Permission: workspace
Working directory: /home/u/repo-a
Additional workspace directories:
  /srv/exports
Additional readable directories:
  /home/u/repo-b
```

The workspace line is omitted when there is nothing beyond the working directory; `none` sits on the readable line when the sub-agent reads nothing beyond its workspace, and `anywhere` when its reads are not confined; a `Network:` line follows when the sub-agent's network is narrowed, naming the setting and the tools it holds for: `Network: remote (shell and web_fetch)`; `Network: none (web_fetch)` at `unrestricted`, where only the tool is withheld; or `Network: remote (web_fetch), none (shell)` where the shell's backend holds the setting as a narrower one. A follow-up's result opens the same way, with the scope as re-admitted against your reach at that moment.

**Network.** Pass `network: "none"` to cut the sub-agent's shell off the network and withhold `web_fetch` from it, or `network: "remote"` to keep both off this machine while other machines stay reachable; the default is your own setting, [`[permissions].network`](../configuration/config-file.md#permissions). A setting above your own is refused, since a sub-agent never reaches wider than its parent, and asking for `remote` or `none` beside `unrestricted` is refused, since an unsandboxed shell cannot hold it; a sub-agent that inherits a narrowed setting at `unrestricted` holds what you hold, `web_fetch` under the setting and a shell nothing sandboxes. An MCP server runs outside the sandbox and keeps its own network: a sub-agent that must not reach the network is also given no server that can, through `allow_servers` or `deny_servers`. A follow-up narrows the recorded setting to yours at that moment, as it narrows the level. The scope lines of a sub-agent whose network is narrowed end with a `Network:` line naming it.

**Tools.** Four lists narrow what the sub-agent sees, and nothing widens it. `allow_tools` names exactly the tools it sees, by name as they appear in your own tool list, built-ins and `mcp__<server>__<tool>` names in one namespace; everything else is withheld, so a worker that needs two tools is spawned with two names rather than twenty denials. A [deferred tool](#deferred-tools) of yours that it names needs no `tool_load` beside it: the worker is given its schema. `allow_servers` names the MCP servers it may see at all; a server outside the list is withheld whole, its tools, its resources and its prompts, and built-ins are untouched. `deny_servers` and `deny_tools` withhold by name as before. The lists compose the way `[tools]` and each `[[mcp.servers]]` compose theirs: a tool must pass every list with an opinion about it, and a deny wins on overlap, so a name in both `allow_tools` and `deny_tools` is withheld. Every list narrows what [`[subagents]`](../configuration/config-file.md#subagents) and your own ancestors already set: denials accumulate down the tree and allow-lists intersect, so a nested `agent_spawn` can only ever narrow further and cannot name back a tool its parent lost. An empty allow-list is refused; omit it to withhold nothing. A name that matches no built-in and no configured server restricts nothing and is warned about. Config is the place to put a restriction you always want, since the failure mode this guards against is an orchestrator forgetting to ask for it.

**Profile.** With [`[subagents].agent_chosen_profile`](../configuration/config-file.md#subagents) on, pass `profile` to run the sub-agent on another configured profile; the parameter lists every configured name. A sub-agent given a profile keeps it on every `agent_followup`, whatever profile the parent has since switched to. Only an act on the sub-agent's own session, such as an import onto another profile, moves it. Without the parameter the sub-agent runs on the parent's profile and follows it across a switch. The parent's own profile needs no naming.

**Context is granted, not inherited.** A sub-agent starts with a clean slate and receives only what you ask for:

- `memory: "read"` grants read access to your memory store. Default `"none"`, because memories from unrelated work are context the sub-agent pays for and reasons from. Sub-agents can never write to the store: record anything worth keeping yourself, from the sub-agent's report.
- `instructions: "inherit"` hands over your [instructions file](../usage/instructions.md) verbatim. Default `"none"`, because those instructions describe *you*: your persona, how to address the user, what to volunteer. A sub-agent handed one task by one of your turns is not you. Grant them when the task needs the project's standing rules and quoting the relevant ones into `prompt` would be lossy or expensive; pass a `skill` when the direction is reusable.

Neither can be granted beyond what you hold yourself, so authority only narrows going down a chain of sub-agents. A sub-agent you gave no memory cannot give its own sub-agents any.

**What it sees.** A sub-agent gets the same per-turn context the root does, over its own registry: the tool discovery index, the skill index, the memories it was granted, and the instructions of the MCP servers it can reach. Its conversation, checklist and scratchpad entries are private; filesystem changes are shared within the workspace it was given.

**Follow-up.** `agent_spawn` returns the sub-agent's id on the first line of its result, above its scope and its report; one called with `background: true` names it in the answer it returns at once. Keep it if you might have a second question: with it you can call `agent_followup` instead of re-spawning one that would have to rediscover everything, or `agent_steer` it while it works.

## `agent_list` / `agent_followup` / `agent_steer` / `agent_delete`

A sub-agent is not a one-shot. Its conversation persists under its own session, so you can go back to it.

- **`agent_list`**: the sub-agents this session spawned, as a table: each one's id, whether it is running, the background task running it, its turn count, last activity and working directory, and what it was asked, which before its first prompt is saved is the label of the task running it. Direct children only: a sub-agent's own sub-agents belong to it and appear in *its* list.
- **`agent_followup({id, prompt, scratchpad?})`**: asks a sub-agent another question. It still has its own conversation, so it can build on what it already found rather than starting from your summary of it. Returns its new report. A sub-agent that is still running, because it was spawned or followed up with `background: true`, refuses a follow-up and says so: reach it with `agent_steer`, or follow up once it has finished.
- **`agent_steer({id, message, interrupt?})`**: puts a message in the sub-agent's inbox and returns at once, with no answer. A sub-agent that is running reads it at its next round boundary, after that round's tool results or after the reply it was writing, which it then answers; one that has finished reads it at the start of the next `agent_followup`, after the follow-up's own words. Either way it arrives under a header naming the parent as the sender and when it was sent. For a correction or a change of course while the work is under way; use `agent_followup` when you want a reply. With `interrupt: true` the sub-agent does not finish its current step first: the answer it is writing is cut and kept as far as it got, and the message is the next thing it reads, inside the same turn; a tool it is running still finishes, and the message follows that tool's result. The cost is the request sent again, so set it when the answer under way is being wasted, not merely when you have something to add. A profile that does not stream has no partial answer to keep: the reply being generated is dropped whole and the request goes again with the message.
- **`agent_delete({id})`**: discards a sub-agent: its conversation, its scratchpad entries, and any sub-agents it spawned in turn. Nothing it wrote to disk is touched. Worth doing once you have what you needed, so a long session isn't carrying every sub-agent it ever ran.

`agent_followup`, `agent_steer` and `agent_delete` take the full id, or any prefix that is unique among this session's sub-agents; a prefix two of them share is refused and both are named. All three refuse an id that isn't a child of the current session, so one session can never drive, steer or delete another's sub-agents.

A parent can also read a sub-agent's conversation directly, without spending a turn on it: [`conversation_search` and `conversation_read`](#conversation_search--conversation_read) take a sub-agent's id, and `session_list` shows the ids.

**All five go together.** Denying `agent_spawn` in [`[tools].disabled_tools`](../configuration/config-file.md#tools-built-in-tool-filters), or setting [`[subagents].max_depth = 0`](../configuration/config-file.md#subagents), removes the four lifecycle tools too: an agent that cannot delegate has no sub-agents for them to act on, and leaving them behind would let it drive the ones a previous run left in the store. `meka tool list` reports all five as `disabled` in either case. Denying only `agent_list` removes just that one.

**A follow-up runs under the terms of the spawn, not your current ones.** The permission level, the scope, the four tool lists, the memory level and the inherited scratchpad names are recorded when the sub-agent is created and replayed on every follow-up. If you spawned a sub-agent at `read` and have since switched to `unrestricted`, following up on it still runs it at `read`. That is deliberate: otherwise a second question would be a way to escalate a sub-agent you deliberately restricted. A sub-agent spawned with nothing named keeps the working directory it was spawned in and follows the rest of your scope; one with a scope of its own keeps that scope. Either way a follow-up re-admits what the sub-agent holds against your reach at that moment, at the level it runs at then: a directory you can no longer grant refuses the follow-up, as does one of its own that a link has replaced since the spawn, and a level you have dropped to narrows it. A [`[subagents].max_depth`](../configuration/config-file.md#subagents) lowered since the spawn reaches it the same way: it nests no deeper than the cap allows at its depth then.

One thing does *not* survive a follow-up, because it only ever lived in memory: which files the sub-agent had read. It is told as much at the start of the turn. Its checklist does survive, read back from its own conversation, so a follow-up still owes what the sub-agent left open. Its context gauge does survive: the follow-up starts from the occupancy the sub-agent's row last recorded, so its first turn back is checked against the ceiling like any other.

One follow-up at a time per sub-agent. A second concurrent call on the same sub-agent is refused rather than interleaved, since both would be appending to one conversation from a view of it that the other has already changed.

## The `skill_*` tools

Skills are knowledge packages stored in `~/.config/meka/skills/<name>/SKILL.md`. The per-turn context lists the installed ones with their descriptions; these tools open, search, and (when enabled) maintain them.

- `skill_read({"name": "<skill-name>"})` returns the full body, prefixed with the skill's base directory.
- `skill_search({"pattern": "<regex>"})` matches each line of every skill, bodies included. This is what reaches skills the capped index did not list, and what answers "which of my skills covers this" when the one-line descriptions do not.
- `skill_write({"name": ..., "description": ..., "priority": ..., "body": ...})` creates or updates a skill. Omitted fields keep their values; a given `body` replaces the existing one whole.
- `skill_edit({"name": ..., "old_string": ..., "new_string": ..., "replace_all": ...})` replaces one exact string in the body and leaves the frontmatter alone. An `old_string` that matches more than once is refused unless `replace_all` is true, and an edit computed against a body that has since changed is refused rather than written over it.
- `skill_delete({"name": ...})` removes the skill's whole directory, bundled files included.

The last three are registered only when [`[skills] agent_managed`](../configuration/config-file.md#skills) is on, and never for a sub-agent. See [Skills](../usage/skills.md) for how to author skills and [Letting the agent manage skills](../usage/skills.md#letting-the-agent-manage-skills) for when to hand authoring to the agent.

## `image_render`

Displays an image the agent has in memory, as base64 bytes or in a scratchpad entry, as a multimodal content block. Complements `web_fetch` (network) and `file_read` (local file) by covering the third case: image data produced on the fly by a command pipeline.

Typical workflow:

```text
shell_execute({"command": "ffmpeg -i input.mp4 -vframes 1 -f image2pipe pipe: | base64 -w0", "scratchpad": "frame"})
image_render({"from_scratchpad": "frame"})
```

Parameters:

| Name | Type | Required | Description |
|------|------|----------|-------------|
| `from_scratchpad` | string | one of two | Name of a scratchpad entry containing base64-encoded image bytes |
| `base64` | string | one of two | Base64-encoded image bytes, passed inline |

Exactly one of `from_scratchpad` or `base64` must be provided. Prefer `from_scratchpad` for large images; inline base64 inflates tool-call JSON.

The bytes must decode to a supported raster image. PNG, JPEG, GIF, and WebP pass through unchanged; BMP, TIFF, ICO, HDR, EXR, TGA, PNM, QOI, DDS, and Farbfeld are auto-converted to PNG. Size cap is ~3.75 MB on the final payload.

Only call `image_render` when the current model supports vision input.

## `conversation_search` / `conversation_read`

Search and read a session's **full** conversation, including earlier turns that [compaction](../usage/interactive-mode.md#compact) summarized and removed from the model's context. Compaction never deletes turns (it appends a boundary and hides the older ones); these tools read the session's history from the store, as the screen and `GET /v1/sessions/{id}/history` show it, so a detail the compaction summary dropped is still recoverable, within [`[session].turn_retention`](../configuration/config-file.md#sessionturn_retention) when that is set.

`conversation_search` searches and returns matching lines, each tagged with a message index (`#N`) and role:

```text
conversation_search({"query": "auth token", "is_regex": false, "limit": 20})
```

- `query` (required): text to search for; a literal substring (case-insensitive) unless `is_regex` is set.
- `sessions`: session ids to search instead of this session, up to 20; a single id may be passed bare. Matches are grouped by session, and the read hint names the session beside the index.
- `is_regex`: treat `query` as a case-sensitive regular expression. Default: `false`.
- `limit`: maximum matches to return (capped at 100), shared across the sessions searched. Default: 20.

`conversation_read` reads turns by the `#N` index that `conversation_search` reports:

```text
conversation_read({"start": 47, "limit": 3})
```

- `start` (required): 1-based message index to read from.
- `session`: the session to read instead of this one.
- `limit`: number of consecutive messages to read (max 20). Default: 1.
- `scratchpad`: save the output to a scratchpad entry instead of returning it inline.

A reply that did not end as an answer or a round of calls is read with how it stopped under it,
`[stop: max_tokens]` for one cut at the output limit, with what its provider said about the stop
after the class when it said, `[stop: refusal: <explanation>]`, and one cut short before its
provider said with what cut it, `[cut: interrupted]`. A reply's words that follow its reasoning or a call are
read under `[text]`, and reasoning with no words in it (sealed, with no summary) is left out.

After a compaction, the summary message reminds the agent that these tools exist. Large tool outputs appear as `<large-output>` references in both `conversation_search` and `conversation_read` results (rather than inlining the full payload); read their full content with `scratchpad_read`.

**Which sessions a call may read** is one rule, shared with `session_list` and `session_search` below: the calling session and its direct sub-agents, by full id or by a prefix unique among them, or every session in the store when the session runs at [`unrestricted`](../usage/permissions.md), the level at which the shell reaches the store anyway. The level is the live one, so a sub-agent at `unrestricted` reads its parent and its siblings; below it the read is one way, parent to sub-agent, because a parent's log may hold reads from outside the sub-agent's boundary. Below `unrestricted`, an id that is not readable gets the same refusal whether or not it exists, so the tool does not reveal which sessions are there. With approvals on this refusal is not put to you, as a path refusal is not.

## `session_list` / `session_search`

The sessions the agent may read, so it can find one before reading it. Both follow the rule above and never refuse: they show what is in reach, which below `unrestricted` is the session itself and its sub-agents, and at `unrestricted` the store.

`session_list` takes no arguments. It lists the calling session first and then its sub-agents, or at `unrestricted` the store's 50 most recent root sessions, one row each with the full id, the last update, a sub-agent's parent, and the title. A listing cut at that count says so. It ends with `This session: <id>`, the one place the agent is told its own id.

`session_search` is [`meka session search`](../usage/sessions.md#searching-sessions) for the agent: the same index, over the sessions in reach.

```text
session_search({"query": "blind spot timestamp", "limit": 10, "include_children": false})
```

- `query` (required): the words to find. What was said is matched, user and assistant text and compaction summaries, not tool calls, tool results or thinking; `conversation_search` covers those within a session.
- `limit`: maximum sessions to return (capped at 100). Default: 10.
- `include_children`: at `unrestricted`, sub-agent sessions too; within a tree they are always in. Default: `false`.

A session whose title holds every word is listed first, the rest by their best-matching message, each row with the id, the last update, the title and the line it was found by. Neither tool is available to a [checkpoint turn](../usage/sessions.md#compacting-a-session), which may save but not read other sessions.

## `context_check` / `context_compact`

Where `conversation_*` reads the **archive** (the full log on disk, including turns compaction removed from the window entirely), `context_*` manages the **live window**.

`context_check` takes no arguments and reports the current state:

```text
Using 84000 of 200000 tokens (42%).
Headroom: 86000 tokens before the context ceiling at 85%. Auto-compaction fires there,
between turns or between two of your tool rounds.
Compaction may keep about 16000 tokens verbatim: recent rounds, with up to 5333
of that spent on the messages received as they were written; the rest
becomes a summary.
Fixed overhead: about 12000 tokens of system prompt and tool schemas (estimated).
Compaction does not reclaim this.
Conversation: about 72000 tokens, which is the part compaction acts on.
Compactions so far: none, so nothing has been summarized away yet.
```

This exists because the pushed `[Context budget]` block is rendered once, at the start of a turn, and so does not move while the agent works. During a long tool loop it is stale. See [What the agent sees](../usage/sessions.md#what-the-agent-sees). The headroom is net of what this round's whole `scratchpad_read` calls have already taken, so it is the room the next read gets.

`context_compact` requests a compaction before the agent's next step. It runs once the current batch of tool calls finishes, and the turn then continues against the summary; one request is honored per turn.

- `instructions`: what to preserve or drop. Active restrictions, authorizations, and commitments must still be preserved.
- `keep_recent`: allow recent rounds to be kept verbatim. Default `true`; a tail is kept only when enough older history can be summarized. `false` requests no retained tail.

The third tool, `context_replace`, is how the agent submits its summary from a checkpoint turn. It is in every catalog, so a checkpoint's request carries the same tool list the turn does and shares its prompt cache, and it is refused outside a checkpoint. It is deliberately outside `[tools]` configuration: no entry can disable it, since that would silently downgrade every compaction to the fallback summarizer. See [Compacting a session](../usage/sessions.md#compacting-a-session).
