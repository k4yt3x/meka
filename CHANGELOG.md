# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/2.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.97.0] - 2026-12-01

### Added

- `/pin [on|off]` pins or unpins the session on the screen.
- `/import <file>` imports a session archive from the screen.
- `/remove <session>` removes a stored session from the screen.
- `meka acp` serves `session/delete`, so an editor can delete a session it lists.
- `meka acp` offers `/task` and `/schedule`, each with `show` and `cancel`.
- `meka acp` offers `/compact`, `/rewind` and `/export`.
- `meka task list` and `meka task show` read background tasks from the shell.
- `meka inbox list`, `add` and `withdraw` read and write a session's inbox from the shell.
- `meka session compact` compacts a stored session from the shell.

### Changed

- **Breaking:** Feed event ids rise but are not consecutive; `feed.gap` says what was missed.
- **Breaking:** A `stream: true` turn refused at its start gets the refusal, not a stream.
- **Breaking:** A held turn whose client has left stops if the feed still reading it falls behind.
- **Breaking:** Export answers 409 while the session is busy or another process holds it.
- **Breaking:** Compacting at `max_concurrent_turns` is refused with 429.
- **Breaking:** `POST …/inbox` accepts an item for a session that cannot be opened; it was a 422.
- **Breaking:** A `PATCH` of a session that cannot be opened is made and answers 200; it was a 422.
- **Breaking:** `meka serve` refuses a `[serve.tokens]` scope it does not have; it was a warning.
- **Breaking:** Import refuses a session that names no profile unless `--profile` is given.
- **Breaking:** Import refuses an archive that lacks a field this version writes.
- **Breaking:** `[skills] enabled = false` hides skills from the model only, not the API or editors.
- **Breaking:** An approval an editor answers `cancelled` stops the turn, as ACP defines it.
- **Breaking:** Over ACP, a skill named after one of Meka's own commands is no longer offered.
- Log targets name their crate (`meka_base::sandbox`, `meka_runtime::session`), not `meka::…`.
- Responses compressed with `zstd` are decoded; a Claude subscription's requests offer it.
- A one-shot's log lines are all under `meka::oneshot`.
- A turn whose inbox items are all withdrawn while it starts is recorded as a canceled turn.
- `inbox.delivered` can be followed by `inbox.withdrawn`, `inbox.deferred` or `inbox.failed`.
- A schedule id that matches several schedules is refused naming two of them in full.
- An interrupted `--oneshot --format json` run reports the usage its turn spent.
- An idle session reports a finished background task at once, not at the next poll.
- A profile edited while a session is open applies from that session's next turn.
- A turn refused before it starts sends nothing to the feeds or the webhooks.
- A busy session answers 409 even when the server is at `max_concurrent_turns`.
- A sub-agent's session can be forked; the copy is a sub-agent of the same parent.
- `PATCH /v1/sessions/{id}` sets a sub-agent's title and pin; its other settings stay refused.
- Deleting a loaded session answers once its background work and sub-agents have stopped.
- `inbox.delivered` and `inbox.deferred` name one item each, on the feed and to the webhooks.
- A turn or `PATCH` sent while a `PATCH` moves the directory, profile or project waits, not 409.
- A turn, compaction or edit sent while a session is being exported answers 409.
- A held turn nobody listens to is stopped when the grace ends, not at its next round boundary.
- On the server feed, a replayed session record is the session as it is at that moment.
- An interrupt's message is announced before the notice of the answer it cut.
- After a rewind, `checklist.updated` and `context.measured` follow `conversation.rewound`.
- A compaction's `context.measured` follows its `context.compacted`, where it came before it.
- During shutdown, any route that reaches a session or the installation can answer 503.
- A `stream: true` turn stopped for falling behind sends `turn.failed` once it has stopped.
- A title set from a session's first prompt is announced with `session.updated`.
- `inbox.deferred`, `inbox.failed` and `inbox.withdrawn` come before their turn's end and name it.
- A sub-agent's start is announced by a `session.updated` after its `session.created`.
- `GET /v1/feed` sends `session.updated` when the server loads a session or lets it go.
- Inbox items of a session that cannot be opened are given up once `inbox_retry_ceiling` passes.
- `[serve].stream_replay_events` counts events kept, so a resuming reader can get fewer frames.
- On the screen, what Enter leaves during a turn survives leaving and waits again on resume.
- Several followups typed during one turn are read by one turn, not a turn each.
- What waits in the inbox rides on a prompt you type from its opening, not its first pause.
- The working row's clock starts over with each turn the session opens on what waits.
- A level, approvals or directory change the session cannot record is refused, not just warned of.
- A level or approvals change from the screen takes effect once the session serves it.
- A terminal that goes away ends the turn as a hangup does, leaving what it was opened on waiting.
- Ctrl+C and signals bound the way out past a turn, login or usage read that ignores its stop.
- `/mcp <server>:<prompt>` is refused when the server cannot list its prompts.
- A followup waiting when a stopped turn ends rides in one turn with what else waits.
- `/exit` during a turn leaves what the turn was opened on waiting, as a signal does.
- An editor that closes a session or goes away mid-turn leaves what the turn was opened on waiting.
- On the screen, what still waits after a stopped turn opens at once, not at the next poll.
- A turn stopped by its holder leaving is recorded `abandoned` or `server_shutdown`, not `client`.
- Words typed as the session opens a turn on what waited become a followup of that turn.
- `/cd` is refused while a turn runs.
- `/title` is no longer refused while a turn runs.
- Canceling a background task that has already finished says so instead of refusing.
- The `/mcp` picker lists the servers the MCP client holds.
- The `/profile` picker lists the profiles served now.
- A schedule's row in the `/schedule` picker says what its gate answers instead of `held?`.
- `/schedule show`'s `withheld:` line says what a tool gate answers instead of `unknown`.
- On resume, the screen's context gauge shows the session's last measurement, not an estimate.
- A screen login to an MCP server that times out, finds no address or loses its server says so.
- `session/load` replays the newest 2,000 entries of history; rewound turns no longer count.
- An editor session idle for 24 hours is let go at that moment, not up to 5 minutes later.
- A session's first title reaches the editor when the turn that set it ends, inbox or failed.
- An editor is told when a session's approvals are switched elsewhere, as for a level change.
- `session/close` waits up to 2 seconds for the background work its session started to stop.
- `meka skill` and `meka memory` refusals match the hosts': no `invalid request:`, no skill path.
- `meka schedule list --format json` gives `withheld` at each session's level, as `show` does.
- On the screen, `/task` and `/schedule` take `show` or `cancel` and one id; other words list.
- Over ACP, `/status`, `/usage`, `/mcp`, `/task` and `/schedule` are answered while a turn runs.
- Over ACP, a local command's answer is a paragraph of its own, a blank line on each side.
- The restricted-token warning says a `workspace` command can delete outside the workspace.
- Below `unrestricted`, the file tools read no device and no socket; a pipe is still read.
- Over ACP, `/compact`, `/rewind` and `/export` during a turn are refused naming what they ask.
- On the screen, `/status`, `/usage`, `/import`, `/remove` and the `/mcp` verbs work during a turn.
- On the screen, a fork whose copy cannot be opened leaves no copy behind.
- Session archives are `format_version` 32; older archives are brought forward on import.
- **Breaking:** Over ACP, closing a session that is not open answers `{}`, not an error.
- **Breaking:** ACP refuses an `additionalDirectories` entry that is missing, a file or masked.
- ACP records and lists `additionalDirectories` in their canonical spelling, as it does `cwd`.
- A memory or skill description cut short in an index ends in `…`, not `...`.
- Subscribing to a resource another session already holds no longer asks the MCP server again.
- A failed tool call reads `Tool error: …`, where it read `Error: …`, another label or none.
- The refusal of an image on a profile without vision names the command or route that turns it on.
- A workspace directory a symlink has since replaced is left out with a warning until named again.
- Upgrading rewrites the directories each session records to their canonical spelling.
- **Breaking:** On Windows a session on a mapped drive is held at its share's path; see the guide.
- The screen's row for a failed turn says what its record keeps, the error's own text under it.
- A failure that is Meka's own reads `internal error; the reason is in the Meka log` everywhere.
- `claude-subscription` matches Claude Code 2.1.334, its new header and login scopes included.
- A `claude-subscription` token refresh names its scopes, as Claude Code's does.
- `claude-subscription` logins, refreshes and account reads are worded as Claude Code words them.
- `chatgpt-subscription` logins, refreshes and account reads are worded as Codex words them.
- `chatgpt-subscription` sends Codex 0.173.0's user agent.

### Removed

- **Breaking:** `[serve].gc_scan_interval`: a session is let go once idle for `idle_timeout`.

### Fixed

- An inbox item withdrawn as a turn was reading it is no longer carried into the conversation.
- A background task's result is marked delivered by the save of the message that reports it.
- A process killed as a turn opened no longer leaves a task's result reported by no message.
- Renaming an account while another Meka runs on it no longer leaves the account needing a login.
- A Meka whose account is renamed or removed elsewhere refuses turns until restarted or reloaded.
- A session is never created, imported or moved onto a project removed at that moment.
- A screen at rest stayed behind on a full core when its terminal went away without a signal.
- Over ACP, a prompt canceled as its turn completes answers `cancelled`, as the protocol requires.
- An inbox item whose turn ends while the model thinks is withdrawn or retried, not lost as read.
- A session reopened right after its release is not refused as attached by another process.
- A turn left open by a process that died is recorded as failed when its session is next opened.
- A request sent while an editor session reopens is served, not refused or dropped.
- An editor is told why an inbox item's turn was refused before it started.
- A session takes a new turn as soon as the end of its last one is announced.
- A `PATCH` whose write to the store fails is refused instead of changing the session.
- The agent is refused a schedule at a level where none of its fires could run.
- A stdio MCP server ignoring a closed stdin is terminated when Meka closes it, not left behind.
- Over ACP, a prompt whose session is closed, or canceled after its turn ends, answers `cancelled`.
- Retrying a detached turn whose `202` was lost replays that `202` instead of starting another.
- A failed tool call reads `Tool error: <message>`, without the tool name and the error kind.
- After a failed memory read, a compacted context lists no memory that has since expired.
- A sub-agent's `image_render` can show a scratchpad entry its parent lent it.
- Stopping a call that waits for another call's write to the same file ends it at once.
- `task_list`, `task_cancel` and the `[Background]` index show a label without control characters.
- **Breaking:** `mcp_resource_unsubscribe` ends only the calling session's own subscription.
- Deleting a session ends its MCP resource subscriptions; releasing it keeps them.
- A call on an MCP server removed, restarted or shutting down says which, not "disabled in config".
- An MCP server's restart keeps every session's resource subscriptions and the updates recorded.
- Unsubscribing from a resource on an MCP server that is down ends the subscription, not an error.
- **Breaking:** HTTP answers a sub-agent at work `409` `turn-in-flight`, not `session-locked`.
- A delete, fork, rewind or export of a sub-agent at work is refused as still running, not as held.
- Turning a profile's `vision` on or off reaches the sessions already open on it.
- Another process cannot take a fork's copy before the fork opens it or takes it back.
- A client joining a session's feed is handed every prompt still parked, however old.
- A `turn.failed` for a slow stream carries `position` and `message_withdrawn` like any other.
- Turn retention deletes an expired turn even when the session is also past the compaction ceiling.
- A rejected attachment is degraded after the previous turn was stopped and its prompt withdrawn.
- A message interrupting a session whose compaction kept nothing no longer empties its checklist.
- A reply cut by an interrupt that joined the prompt is no longer missing from the history.
- A call a retried reply repeats under the same id is no longer shown dropped and started twice.
- A tool that panics during a compaction's checkpoint fails its call instead of ending the turn.
- A compaction summary quotes the request in flight line by line, as it quotes received messages.
- A request over `max_request_bytes` after a switch or under a fallback fails, not degrades.
- Meka's own refusal of a request over `max_request_bytes` is no longer worded as the provider's.
- A stopped background task no longer leaves scratchpad entries its outcome would have written.
- An image redaction is counted and announced once when the round that reported it is retried.
- A degrade undone because its retry failed says the content is back in the session.
- A background call's start notice shows its label sanitized and shortened, as task listings do.
- `meka mcp add` no longer logs the key an MCP server's `url` takes from the environment.
- `meka session export -o -` and `meka skill show` print to a terminal without control characters.
- `meka memory export`'s refusal of a directory that holds files names `--directory`.
- `meka serve` and `meka acp` no longer drain at startup when a signal cannot be listened for.
- An editor's error answer to an approval prompt denies that call instead of stopping every turn.
- An editor's approval prompt shows the call without control characters or bidi overrides.
- Ctrl+C on the screen no longer denies an approval a background task asked and nobody saw.
- The `/mcp` server list no longer replaces an open approval on the screen, which hung the turn.
- A screen prompt, skill or MCP prompt with images that cannot start gives its images back.
- A resumed or reloaded screen shows a failed turn's error and `! Interrupted`, as live.
- Screen refusals while it waits on work of its own name that work, not a running turn.
- An approval answered after its question closed leaves no `Allowed` row on the screen.
- The screen takes the terminal before it starts `--prompt`'s turn, and fails if it cannot.
- `[session].retention` and `[serve].delete_on_idle` keep a session with an undelivered inbox item.
- An import refuses an archive whose event carries inline bytes labeled as a non-image type.
- A compaction during the turn sweep no longer deletes a turn whose messages still stand.
- **Breaking:** `GET /v1/sessions/{id}/turns` answers `404` for a `before` that names no turn.
- A resume refused after reading the session no longer writes to it or moves it ahead for `-c`.
- One damaged turn record no longer fails every session listing.
- An MCP server's question during a call no longer reaches another session after a restart.
- A sub-agent's MCP call after its server restarts reaches the restarted server.
- A stopped or timed-out MCP reconnect no longer leaves its server process running.
- A resource URI an MCP server reports reaches the model and the log sanitized and bounded.
- An MCP tool result's 4 MiB text ceiling counts embedded resources and structured content too.
- Meka stops reading an MCP server's tool, resource or prompt listing once past its cap.
- `memory_write` refuses the tier of a project that no longer exists.
- `agent_list` shows what a sub-agent was asked without control characters.
- A running sub-agent's writes and reads narrow at once when its parent's level or directory moves.
- A config write is refused, nothing written, while a file `[serve]` or `[web]` names is gone.
- A cleared MCP OAuth grant is revoked even when serving or writing `config.toml` then fails.
- A failed MCP server edit takes back the bearer token or client secret it had already stored.
- `config_changed` reads true for an outside edit that lands while Meka writes a device id.
- **Breaking:** `PATCH /v1/profiles/{name}` with a blank `name` is a `422`, as on an account.
- An export no longer changes the directory it is written into to mode `0700`.
- At `unrestricted`, `file_read` reads a process's `/proc` entries.
- `/proc/mounts` and `/proc/net/*` stay readable below `unrestricted`, as documented.
- A feed client reconnecting after a restart or an eviction is handed the last turn's terminal.
- A follow-up holds a sub-agent to a `[subagents].max_depth` lowered since its spawn.
- A sub-agent spawn cut off by its turn's end no longer leaves an empty sub-agent behind.
- A stop ends `file_edit`, `file_write` and `scratchpad_load_file` waiting on a named pipe.
- With reads confined, a command under Bubblewrap sees a readable directory under `/dev/shm`.
- Under Landlock alone, a workspace directory at `/dev/pts` no longer opens other terminals.
- Opening or editing a stored session no longer fails as locked when a server checks its lock.
- A session whose profile a shell renamed is refused its next turn, naming the reload or restart.

### Security

- RUSTSEC-2026-0594: nonce reuse in encrypted cookies (`cookie` 0.18.3); Meka uses none.
- Meka's own directories are refused by any path, macOS's `/System/Volumes/Data/...` included.
- A confined command could read Meka's own directories through a second mount of them on Linux.
- A confined command could move the workspace boundary with a symlink at a workspace directory.
- Below `unrestricted`, `file_read` could read another terminal and take what was typed there.
- On macOS, below `unrestricted`, `file_read` could read Meka's own descriptors through `/dev/fd`.
- A follow-up could resume a sub-agent where a symlink at one of its directories led.
- The read tools could read Meka's own directories under `$XDG_RUNTIME_DIR` below `unrestricted`.
- A process's `/proc` entries were readable below `unrestricted` with no Meka directory present.
- Over HTTP, a `config.toml` that fails to parse is named by line and key, never by a value.

## [0.96.2] - 2026-11-22

### Security

- RUSTSEC-2026-0592: stack overflow on deeply nested `blob:` URLs (`url` 2.5.9).

## [0.96.1] - 2026-11-19

### Fixed

- `back to bottom` stands on the composer at the default padding, not half a row above it.

## [0.96.0] - 2026-11-18

### Added

- `meka serve --exit-on-stdin-close` shuts the server down when its standard input closes.
- `GET /v1/info` reports `default_working_directory`, where a session works when none is named.

### Changed

- **Breaking:** A working directory whose path is not valid Unicode is refused, not misrecorded.
- On Windows, Ctrl+Break and a closing console end a run or a server cleanly, as SIGTERM does.

### Fixed

- Answers stream as they are written on endpoints that close reasoning late, such as llama.cpp.
- On Windows, `meka.exe` starts without the Visual C++ Redistributable installed.

## [0.95.0] - 2026-11-16

### Added

- The screen and `meka acp` open a turn when a session's inbox has an item waiting.
- The screen and an editor say when a failed inbox item will be tried again, or was given up.
- An editor shows what each finished background task returned, on a card a reopened session keeps.
- In the composer, a click places the cursor, and a tall draft scrolls with the wheel.
- The session feed carries `schedule.fired`, and the inbox listing shows a waiting fire.

### Changed

- **Breaking:** Scheduled jobs are schedules: `/v1/jobs` is `/v1/schedules`; see the upgrade guide.
- **Breaking:** A schedule's `schedule` field is `timing`, and every `job_id` is `schedule_id`.
- **Breaking:** `meka schedule list --format json` prints `schedules`; its table says "Timing".
- **Breaking:** `[schedule].max_jobs` is `max_schedules`; the old key is refused by name.
- **Breaking:** A schedule fires when due, mid-turn or not; its fire waits in the session's inbox.
- **Breaking:** `schedule.fired` is sent when a fire is queued, names its item and has no `status`.
- **Breaking:** `turn.started` names `item_ids` and `schedule_ids` for a turn opened on fires.
- **Breaking:** `meka acp` reads and writes files on disk unless `[acp].client_filesystem = true`.
- **Breaking:** ACP sends a background report as tool calls, not a notice; see the upgrade guide.
- **Breaking:** `tool_call.completed`, and ACP's call updates, give a large result as history does.
- **Breaking:** A start level outside `[permissions].enabled` is refused; see the upgrade guide.
- **Breaking:** A misspelled `MEKA_PERMISSION` or `MEKA_SANDBOX_BACKEND` stops the run at startup.
- **Breaking:** An import takes this installation's level and approvals, or `--permission`'s level.
- **Breaking:** An import leaves out an archive's directory that is not a directory here.
- **Breaking:** A gate on an MCP tool sees repeated structured content once; see the upgrade guide.
- A running turn reads a fire at its next pause; an idle session gets a turn for it at once.
- A schedule has one waiting fire: a later occurrence joins it, and it says how many it stands for.
- A fire whose turn fails in a way waiting can change is tried again, as an inbox item is.
- After a restart, `meka serve` no longer reruns a fire whose turn the model had begun to answer.
- Canceling a schedule withdraws its unread fires; a server that cancels it says `inbox.withdrawn`.
- A turn opened on a fire posts `turn.finished` or `turn.failed` to webhooks.
- In the composer, Up and Down move by rows as drawn; recall starts from the first or last row.
- On the screen, a steer typed too late for its turn is answered as soon as that turn ends.
- On Unix a `!command` has no terminal, so one that asks for a password fails at once.
- `file_search` skips a file it finds a NUL byte in, and says how many it skipped.
- An MCP image in a format providers do not take, such as BMP or TIFF, arrives converted to PNG.
- MCP tools follow the built-in ones in a request, sorted by name, whichever server answers first.
- Session archives are `format_version` 30; older archives are brought forward on import.

### Removed

- **Breaking:** `[schedule].max_consecutive_fires`; a config that sets it is refused by name.

### Fixed

- The approval prompt and an MCP server's question scroll what is longer than their rows.
- An approval prompt names the sub-agent asking, and a question its MCP server, in an editor too.
- An MCP server's URL shows ahead of its message, and one that is not `http` or `https` is refused.
- A reply that nests thousands of quotes or lists no longer crashes the screen.
- A command's live output goes on past a byte that is not UTF-8.
- On the screen, a lit block goes dark when the mouse rests 3 s or the terminal loses focus.
- A recalled prompt changed by a new line, a completion or a search is no longer lost to Up.
- The screen's `/resume` gives the session its own instructions files, gauge and compaction count.
- The screen's `/resume` and `/fork` are refused while a background task runs, keeping its report.
- The screen starts no further turn once it is told to leave, by `/exit` or a signal.
- Command output with a code fence in it stays inside its block in an ACP editor.
- Over HTTP, an account with no credential or a login to redo answers 422 naming its login route.
- Over ACP, a subscription login that must be redone is an `InvalidParams` naming the command.
- Building or moving a session over HTTP answers each refusal with its own status, not a 500.
- A write over HTTP other than `POST /turns` runs to its end when its client hangs up.
- A session load cut short or a refused session `PATCH` no longer leaves the session locked.
- `session.created` and `session.updated` carry the record `GET /v1/sessions/{id}` answers.
- `meka serve` no longer keeps every event of a running turn in memory until the turn ends.
- A schedule whose session is mid-turn no longer holds back other sessions' schedules.
- A schedule gate that times out or prints past its limit stops every process it started.
- A `!command`, shell gate or MCP `headers_helper` answers when a child still holds its output.
- An MCP tool call cut off before its answer fails saying it may have run; it is not sent again.
- An MCP server whose tools cannot be listed shows as failed, and a required one refuses turns.
- MCP results that repeat their structured content as text reach the model once.
- An MCP image that does not decode is replaced by a note instead of breaking later requests.
- An MCP server listing its tools again keeps their place, so a reconnect keeps the prompt cache.
- `file_search` and `file_find` stop at their 60-second budget, inside one large file too.
- `file_search` skips a file with a line over 16 MiB instead of reading the line into memory.
- A memory export whose values hold commas or brackets, or read as YAML numbers, imports back.
- A compaction on `openai-chat-completions` streams when the session's turns do.
- A Chat Completions reply that is not a completion, or an error inside a stream, is shown as sent.
- Past 100 images, a Claude request redacts down to 80, so later rounds keep the cached prefix.
- A subscription's usage, profile and statistics reads are abandoned after 30 seconds.
- Stopping a turn ends an automatic compaction's summary request instead of waiting it out.
- A one-shot run sent SIGTERM or SIGHUP stops its command, saves its turn and prints its answer.
- Bubblewrap commands run where a masked directory, such as `$XDG_RUNTIME_DIR`, does not exist.
- A write that meets another Meka process mid-write waits up to 5 seconds, not failing at once.
- A refused store upgrade no longer leaves a new copy of the store on every retry.

## [0.94.0] - 2026-11-12

### Added

- Thinking shows open on the screen as it streams, then folds; `display.expand_streaming_thinking`.
- The HTTP API reports a turn the profile's output cap left no room for as `output-cap-too-large`.

### Changed

- **Breaking:** `[display].prompt_padding` takes `none`, `half` or `full`; see the upgrade guide.
- **Breaking:** `[web].user_agent` is `[web].headers`, a table of headers; see the upgrade guide.
- The composer and sent prompts have half a row of gray above and below their words by default.
- Hints such as `Copied 3 rows` show above the composer, no longer over the context gauge.
- `web_fetch` sends the headers Chrome sends for a page opened in a tab, not its user agent alone.
- `web_fetch` refuses `Host` and `Accept-Encoding` in a call's `headers`, since Meka sets both.
- `chatgpt-subscription` sends Codex CLI's `originator` and user agent where it sent Meka's.
- A line whose `/` no command name follows, such as a pasted path, goes to the agent.
- A line that opens with a space goes to the agent as words, whatever follows the space.
- Session archives are `format_version` 28; older archives are brought forward on import.

### Fixed

- A hint given while a panel or a question is open shows above it, where it was hidden.
- A request rejected over the profile's `max_output_tokens` fails naming it instead of compacting.
- A `!` line pasted into the composer goes to the agent; only the shell mode runs a command.

## [0.93.0] - 2026-11-11

### Added

- A compaction's JSON says whether the person asked to keep recent turns: `person_keeps_recent`.

### Changed

- **Breaking:** Other providers' reasoning goes to Responses endpoints; see the upgrade guide.
- **Breaking:** `/compact` keeps only its summary, as does `POST /compact` without `keep_recent`.
- **Breaking:** `encrypted_reasoning = false` no longer keeps encrypted reasoning from its host.
- **Breaking:** A rejected request on a fallback fails instead of retrying with content removed.
- **Breaking:** A request rejected right after a profile or model switch fails and says what to do.
- A Responses endpoint gets its own readable reasoning back, as Chat Completions endpoints do.
- Claude's and OpenRouter's summarized reasoning is recorded as a summary, which OpenAI accepts.
- A request retried without Claude's thinking, after a rejected signature, now says so.
- Session archives are `format_version` 27; older archives are brought forward on import.

### Fixed

- A Messages stream that restates usage between deltas no longer cuts the reply after a word.
- A reply's token counts take each figure the provider last stated, zero included.
- History keeps a Claude text block with no words, and frames outside the protocol, as returned.
- A Responses reply keeps words a server sends only when a part or an item ends.
- A Responses reply sent only in its final event, an incomplete or failed one too, is kept.
- A Responses message of several parts keeps each part's citations and goes back as one message.
- A Responses refusal goes back with its `phase`, and a call takes its id and name from its end.
- OpenAI usage counts cache writes, and a failed Responses reply keeps its usage.
- History keeps the Responses events Meka does not read, such as ChatGPT's metadata.
- A compaction that kept only an unanswered prompt reports `kept_recent` as `false`, old ones too.
- A redacted thinking block Claude cannot verify is retried without thinking, as a signature is.

## [0.92.0] - 2026-11-10

### Added

- Each reply records how it stopped, its model, profile and usage; history and exports show a cut.
- A compaction that fails stays in the history with what it did; editors and exports show it.

### Changed

- **Breaking:** HTTP history and the feed type Meka's notes and replies; see the upgrade guide.
- **Breaking:** `stop_reason` gains `tool_use`, `context_window`, `content_filter` and `unknown`.
- **Breaking:** An unparsable call's `input` is `{}`, with what the model sent under `unparsed`.
- **Breaking:** `refusal_text` holds only the model's own words.
- **Breaking:** An empty reply streams nothing to ACP or the feed.
- **Breaking:** A tool call in a shape its protocol does not define is kept and not run.
- **Breaking:** ACP refuses a request sent before `initialize` is answered, and a JSON-RPC batch.
- **Breaking:** ACP's fallback prefix is `[Meka]` or `[Meka warn]`; read severity from a `notice`.
- Replies go back to the provider with their reasoning and citations wherever the protocol allows.
- `claude-subscription` matches Claude Code 2.1.322.
- A ChatGPT login redirects to `127.0.0.1` rather than `localhost`, as Codex 0.167 does.
- `/resume` and `/fork` on the screen refuse while a sub-agent still runs.
- Session archives are `format_version` 26; older archives are brought forward on import.
- An MCP server is told when Meka stops waiting on it; a message over 16 MiB is refused.
- MCP OAuth refuses a link-local address, and a loopback one unless the `url` names loopback.

### Fixed

- Empty, stopped and failed replies are recorded as returned, reasoning and tool calls included.
- Fields a provider returns, such as `reasoning_details` and citations, are kept, streamed or not.
- A tool call whose arguments are not a JSON object is refused rather than run without them.
- Refusals, content filters and context-window cuts are reported as such, not as errors or answers.
- The screen says when a round of tool calls stopped at the output limit.
- Claude and Responses streams whose parts overlap or arrive unstreamed keep every part, in order.
- A malformed stream frame fails the attempt rather than leaving a hole in the reply.
- A turn kept through a compaction shows what was said, not the context's rewrite of it.
- `/resume` on the screen no longer carries the last session's usage totals onto the new one.
- A schedule no longer fires twice across a daylight-saving jump, and `7L` runs on the last Sunday.
- `tool_search` finds a tool whose name is longer than 128 bytes.
- An ACP `initialize` asking for a newer protocol without `clientInfo` is answered with version 1.

### Security

- RUSTSEC-2026-0459 (CVE-2026-119375): memory disclosure via a crafted `-wal` file (SQLite 3.54.1).

## [0.91.0] - 2026-11-08

### Added

- A backgrounded `agent_spawn` or `agent_followup` names its sub-agent as soon as it starts.
- `agent_list` shows whether each sub-agent runs, its task and what it was asked.
- `task_list` shows the sub-agent each task runs.

### Changed

- **Breaking:** Only tools whose call can outlast a round take `background`; see the upgrade guide.

### Fixed

- A background call's argument errors come back at once rather than in a later report.
- An image a background call returns is saved to a scratchpad entry instead of dropped.
- A background sub-agent or MCP call no longer reports its progress into calls on screen.
- A task's `subagent_id` is set when its call returns, and for `agent_followup` too.
- `checklist_read` and every checklist result show an item open again once its task has reported.

## [0.90.0] - 2026-11-07

### Added

- Profiles take a `parameters` table of request fields sent as written, such as `temperature`.
- A `chatgpt-subscription` profile asks for Codex's Daybreak with `cyber_access_program`.

### Changed

- The status row and a panel's last row sit on the terminal's background, in its own colors.

### Fixed

- Startup warns about a profile's `deferred_tools` when its backend never sends it.
- Text stops a column short of the right edge in the transcript, composer, panels and questions.
- A wrapped row in `/help` or another panel's listing continues under its own column.
- The approval prompt no longer splits a long argument's rows away from their tree.

## [0.89.0] - 2026-11-06

### Added

- `GET /v1/sessions/{id}/history` and `/context/messages`: what a session said, what the model sees.
- `POST /v1/sessions/{id}/fork` takes `turn_id` to branch the conversation before that turn.
- A session search hit carries `excerpt_position`, its place in the session's history.
- `[display] prompt_padding = false` drops the gray row above and below the composer and prompts.

### Changed

- **Breaking:** `GET /messages` is gone, and `/turn`, `/stream`, tasks, jobs and memories moved.
- **Breaking:** session search is `GET /v1/sessions?q=`, and every listing filter applies to it.
- **Breaking:** `position` replaces `revision` in a conversation's `ETag`, events and edits.
- **Breaking:** turns, rewinds and compactions answer with history items, rewinds take `turn_id`.
- **Breaking:** events, response fields and `GET /export`'s answer changed; see the upgrade guide.
- **Breaking:** a memory search hit's `snippet` is `excerpt`, over HTTP and in `--format json`.
- **Breaking:** `meka history` is `meka recall`, and its JSON listing key is `recall`.
- **Breaking:** Problem `type` URIs moved to `https://meka.bot/errors/`.
- A compaction's spend counts toward its turn, and one run between turns is a turn of its own.
- The compaction summarizer uses the profile's thinking setting instead of turning thinking off.
- Session archives are `format_version` 22, which an older meka refuses to import.
- `conversation_search` and `conversation_read` read a session's history as the screen shows it.

### Fixed

- `/rewind` and `meka session rewind` stop at a compaction summary instead of emptying the context.
- History shows each turn a compaction kept once, where and when it was said, until it is rewound.
- A compaction summary that comes back empty is asked for once more instead of failing.
- Session search no longer matches, or ranks a session by, a message a rewind took back.
- A rewind or retry after a failed save or a crash cuts the conversation in the right place.

## [0.88.3] - 2026-11-05

### Fixed

- A failed turn's message no longer says the provider's response is in the meka log.

## [0.88.2] - 2026-11-05

### Changed

- The startup banner draws the slanted `M` of meka's icon, with a shadow.

## [0.88.1] - 2026-11-04

### Fixed

- A compaction's checkpoint can call `memory_edit`, and its report names each changed memory once.
- A compaction's checkpoint can merge, rename and load files into scratchpad entries.

## [0.88.0] - 2026-11-02

### Added

- The screen folds each finished run of thinking and tool calls into one row; `display.fold_steps`.
- The screen draws an image sent with a prompt as a picture in colored half-block characters.
- Every turn records the permission level it ran under; HTTP turns carry it as `permission`.
- ACP: a compaction shows each call its checkpoint makes, such as the memories it writes.

### Changed

- **Breaking:** `display.status_row` and `display.turn_end_summary` refuse a fact listed twice.
- **Breaking:** ACP: an editor without compaction entries sees a compaction as a tool call card.
- A call's row shows a command's first lines, a path from the working directory and how it failed.
- An MCP call is shown by its first text argument on screen, in editors and in approval prompts.
- A compaction on the screen is a `→← Context compacted` rule that opens to its steps and summary.
- The screen is restyled: shaded code blocks, tinted diffs, and a level-colored bar on prompts.
- Copying from the screen leaves out the gutter and copies a folded code line as one line.
- The wheel scrolls one row per event the terminal sends, not three; `display.wheel_rows`.
- The status row shows the level, profile, path, project and readings; `display.status_row`.
- The session id is no longer shown on a resume unless `display.show_session_id_on_resume`.
- Session archives are `format_version` 21; a 0.87 archive is read as it is.

### Fixed

- A resumed session draws calls, messages, reports and checklists as the live session did.
- Another client's message that arrives mid-turn shows on the screen and in editors.
- `/resume` leaves nothing of the previous session: its rows, scheduled fires or reports.
- `/rewind` and `/fork` no longer repeat stage directions or drop a `!command` or a followup.
- A steer or a call that never ran no longer shows as waiting or running.
- A provider that reuses call ids no longer has one call's result shown on another's row or card.
- A background command's output no longer streams into a later call's row or card.
- A phone photo reaches the model upright when meka shrinks or converts it.
- Pasting a large image or reading the clipboard no longer freezes the screen.
- Copying wide characters from the screen no longer puts a space after each.
- ACP: a compaction shows its summary as written, on a reopen too, and no error when canceled.
- ACP: a reopened session reports each result with the change it recorded and its `rawOutput`.
- ACP: an approved call from a compaction's checkpoint no longer leaves a card running.
- ACP: a sub-agent's approval prompt has a card of its own and leaves the `agent_spawn` card alone.

### Security

- RUSTSEC-2026-0433: quadratic parsing of nested image wikilinks (`pulldown-cmark` 0.13.6).

## [0.87.0] - 2026-10-31

### Added

- Cron jobs take an IANA `timezone`; without one they run in the machine's zone.
- OpenAI accounts and profiles can turn encrypted reasoning, summaries, cache keys and usage off.
- Account key `max_tool_name_bytes`, for an endpoint that limits tool names below its protocol.
- HTTP: messages carry invoked skills and prompts, and attached files, as blocks of their own.
- `meka instructions show` and `path` take `--format json`.

### Changed

- **Breaking:** `MEKA_CONFIG_DIR` and `MEKA_DATA_DIR` must be absolute paths.
- **Breaking:** Flags that do nothing where they are given are refused, as `--prompt` on `serve`.
- **Breaking:** OpenAI backends ask for encrypted reasoning, a summary, a cache key and usage.
- **Breaking:** A tool's boolean, number or object argument of the wrong type is refused.
- **Breaking:** HTTP: feed event ids start from the clock; instruction paths need `config:r`.
- A steer or a finished background task that arrives while the reply is written continues the turn.
- MCP: a reconnect, asked for or after a `headers_helper` 401, opens anew and lets calls finish.
- Reasoning a provider sealed is sent back only to the endpoint that sealed it.
- A store upgrade refuses to run while another meka process has the store open.
- Session archives are format 18, which links a compaction's kept turns to their originals.
- ACP: a local command runs only when sent alone, and a read-only editor's files are read from disk.
- HTTP: the feed replays at most 16 MiB, and a read-only reader no longer keeps a session loaded.
- Session import refuses blobs that are not images, and blobs are served with `nosniff`.
- The large-instructions warning fires past 5% of the session's context window.

### Fixed

- Confined commands can no longer move meka's own directories or read terminals and input devices.
- A scheduled job's gate reaches no further than its session's network and read limits.
- Images fit Claude's limits (photos stay JPEG, at most 100 a request); BMP is converted to PNG.
- Whitespace-only text no longer breaks every later Claude request.
- A stream kept alive with comments is not cut after five minutes; unindexed tool calls stay apart.
- Tools fit the backend that serves them: a fallback gets its own, and long MCP names are shortened.
- A ChatGPT context overflow reported mid-stream compacts and retries the turn.
- MCP: two processes no longer spend one OAuth refresh token, and a verbose helper no longer stalls.
- A compaction's kept turns show once in history and search; a failed one is not retried at once.
- Fork and import no longer block other processes; import stores UTC and refuses unknown values.
- Skills, MCP prompts and attached files no longer title, replay or export as their full text.
- Removing a project clears it from sub-agents; same-named memories in two projects stay apart.
- `meka serve` no longer deletes a pinned session when it goes idle.
- The screen's input history expires with the retention windows.
- Background tasks stopped by an exit, a signal or a closed session report `interrupted`.
- A background outcome is never lost to a failed turn; one naming a scratchpad entry lands there.
- A failed sub-agent turn still returns its id, and sub-agent turns no longer count as the parent's.
- Tool calls: blanks read as left out, a bare-string checklist works, and parallel edits both apply.
- ACP: loading a session replays the whole conversation, saying each compaction once.
- ACP: approvals, notifications, idle sessions and `usage` behave as the protocol defines them.
- The screen and ACP follow a profile or project another client set on the session.
- Screen: an attached image goes with a skill or an MCP prompt; other commands refuse it.
- Terminal output drops escape sequences, piped stderr has no color, and a cut reply says so.
- A browser login no longer gives up on a silent connection or a stray callback.
- HTTP: a token removed from the config stops working on reload; every finished task is announced.
- Memory listings no longer crash on dates out of range.

## [0.86.0] - 2026-10-29

### Changed

- The screen draws a line as markdown while it streams, not as raw text until the line ends.
- A table's columns fit by word: an identifier stays whole while the prose beside it wraps.
- Turns `/rewind` drops leave the screen, on a resume too, and its row counts turns.
- Session archives are `format_version` 17; a 0.85 archive is read as it is.

### Fixed

- A wrapped list item, numbered or nested, continues under its own text rather than at the edge.
- The screen no longer breaks a line inside a word, as between `(` and the code span it opens.
- A paragraph after a nested list stays in its item instead of being drawn as a bullet.
- A list or code block inside a quote or a list item keeps the quote's bar and the item's indent.
- A link shows its URL once, as its text when it has none, and a linked image shows both URLs.
- Chinese and Japanese text wraps between characters, and a closing mark never starts a row.
- A row that fills the width exactly up to a space no longer breaks one word early.
- A `#` line in a `~~~` or indented code block no longer gets a blank row after it.
- A resume shows a joined prompt once, and a rejected one as it was, with no `Rewound` row.
- An emoji its presentation selector widens no longer pushes a row past the window's edge.
- Resizing the window no longer flashes a blank screen: the new layout is ready before the repaint.
- Claude no longer rejects every turn once an MCP server renames or drops a tool the agent loaded.
- A Claude session whose earlier thinking the API rejects resends without it instead of failing.
- A reply of only thinking keeps that thinking when meka asks the model to answer in words.

### Security

- RUSTSEC-2026-0414: exponential output growth on empty-text wikilinks (`pulldown-cmark` 0.13.5).

## [0.85.0] - 2026-10-28

### Added

- HTTP: `/v1/accounts`, `/v1/profiles` and `/v1/mcp` manage the installation without a shell.
- HTTP: new `config:r` and `config:w` scopes guard them; `config:w` is as powerful as a shell.
- HTTP: subscription accounts and MCP servers log in through the browser, no terminal needed.
- HTTP: `PUT /v1/instructions` writes the standing instructions for sessions opened after it.
- HTTP: a write applies at once, MCP servers included; a tool policy change keeps the connection.
- HTTP: `POST /v1/config/reload` applies a shell's edits; `GET /v1/config` says what awaits one.
- HTTP: a write or a reload refuses a file the next start would refuse, naming the setting.
- HTTP: an MCP elicitation reaches a session with `supports_elicitation` as `elicitation_required`.
- HTTP: a `context.measured` feed event says what is in context after every provider round.
- `meka mcp get` and `GET /v1/mcp/{name}` show every key as written and which `[mcp]` supplies.

### Changed

- **Breaking:** A start refuses any profile that cannot run, not only the default.
- **Breaking:** `meka profile remove` refuses the default while two or more profiles would remain.
- **Breaking:** An MCP credential is sent only to the endpoint it was stored for.
- **Breaking:** An unset `${VAR}` in an MCP `url` refuses the upgrade and storing its secret.
- **Breaking:** `meka account add` refuses an OAuth flag its backend never reads, not drops it.
- **Breaking:** `GET /v1/mcp` answers an object holding `servers` and `orphaned_credentials`.
- **Breaking:** `meka mcp get --format json` carries `auth` whole and renames the origin fields.
- **Breaking:** OpenAPI: the responses body's `outcome` schema is `ResponseOutcome`.
- **Breaking:** ACP: a background report is a `notice` or an agent chunk, never a user message.
- ACP: `usage_update` follows every provider round and a reopened session, not the turn's end.
- `meka serve` starts with no profile configured; a session that names none is refused instead.
- Adding a second profile makes the first one `default_profile`, so the default stays put.
- HTTP: the profile `meka serve --profile` names stays the default; it is not renamed or removed.
- `meka profile rename` refuses only while a session or a pinned sub-agent runs on the new name.
- HTTP refusals name this API's remedy, never a shell command.
- A failed MCP server shows its bare cause, and the login or secret it needs when that is why.
- `meka mcp login` keeps the stored login until the new one succeeds.
- Account and profile names are refused with whitespace at either end.
- `meka account add` and `rename` refuse a name a removed account's credential is still under.
- `--eager-load-tool` may name an MCP server that is added later.

### Removed

- **Breaking:** `resource` in `[mcp.servers.auth]`; the server's `url` is the resource.

### Fixed

- `meka mcp logout` and `remove` revoke a stored OAuth grant at the provider; they sent nothing.
- A `client_credentials` MCP server connects without a `resource` key; it was always refused.
- An MCP login completes against an authorization server that sends `iss` (RFC 9207).
- `meka mcp login` waits the full 120 s it announces for the browser; it stopped at 30.
- Browser logins say why they failed and keep waiting through a stale tab or a codeless paste.
- `meka mcp add`, `remove`, `enable` and `disable` work on a config with an unknown key elsewhere.
- A server's own MCP elicitation ends with its call; accepting a URL sends no content.
- `meka account remove` refuses before deleting anything; a failed `account add` leaves no entry.
- HTTP: a project rename announces each moved session on the server feed.

## [0.84.0] - 2026-10-26

### Added

- Projects: `meka project add|list|rename|remove` define memory tiers beside the global one.
- A session opens on a project with `--project`, `/project`, HTTP `project` or an ACP config option.
- Only a project's sessions see its memories; `memory_write` and `memory_search` take `tier`.
- `meka memory import <dir>` restores an export; `memory export` writes one directory per project.
- `GET /v1/projects` lists projects; `project` on the memory routes and `session list` picks one.
- HTTP: `POST`, `PATCH` and `DELETE` on `/v1/projects` add, rename and remove a project.
- `meka tool show <name>` prints a built-in tool's schema as the model receives it.
- Every compaction says what set it going, which strategy wrote it and which memories it wrote.
- The screen shows a row for every compaction, automatic ones included, and a word while one runs.
- HTTP: `context.compacting` and `context.compaction_failed` events; `compactions` in one-shot JSON.
- ACP: `compaction_update` and `notice` updates for a client that advertises the capability.
- `network = "remote"`, in `[permissions]` and on `agent_spawn`: other machines, not this one.
- Windows: the `appcontainer` backend hides the store and holds the read boundary and the network.

### Changed

- Inline memory bodies share a 32 KiB budget, `[memory] inline_max_bytes`; it was a fixed 4 KiB.
- A memory write past the budget is refused; a body is shown whole or listed by description.
- The status row, `meka memory list` and `meka session list` show the project once one exists.
- The screen's banner names the build and counts the servers, skills, memories and instructions.
- `context.compacted` and the `compaction` marker add `trigger`, `memories_written`, `kept_recent`.
- A compaction from before 0.84 replays as an automatic one at the ceiling; see the upgrade guide.
- The ACP `[meka]` chunk for a compaction uses the screen's words; see the upgrade guide.
- Session archives are `format_version` 16; an older archive is brought forward on import.
- A compaction's checkpoint keeps the turn's tools and images, so it reads the prompt cache.
- `context_replace` is in every tool catalog and refuses to run outside a compaction.
- **Breaking:** `[shell].sandbox_backend` refuses another platform's value; see the upgrade guide.
- Windows takes `appcontainer` or `restricted-token` as its backend and warns once on the fallback.
- A backend that cannot hold a network setting holds the next narrower one, and startup says so.
- A confined command on Windows cannot read or set the clipboard, drive windows or inject input.
- Landlock under `network = "none"` closes UDP too on kernel 7.2+; it closed TCP alone.
- An ACP `initialize` naming a protocol version meka lacks is answered with the one it speaks.
- Claude subscription parity moves to Claude Code 2.1.310.

### Fixed
- `/mcp login` reconnects the screen's server with the credential the login stored.
- `meka mcp login` and `/mcp login` ask again after a pasted callback they cannot read.

- A thinking block that arrives mid-reply is stored where it arrived, as the live turn showed it.
- Every tool reads a blank optional argument as left out and refuses a wrong type by field name.
- A list argument takes one bare string as its entry and drops a blank entry.
- A library's warning reaches the screen as its own line, without `log.*` location fields.
- Copying from the transcript no longer warns when no clipboard manager takes the text.
- A session `PATCH` or rewind no longer reports a running turn in its reply or on the feed.

### Security

- RUSTSEC-2026-0385: non-constant-time mask generation and `u128` comparisons (`ctutils` 0.4.5).
- RUSTSEC-2026-0386: I/O safety violation in `AsyncFd` constructors (`tokio` 1.54.1).

## [0.83.0] - 2026-10-21

### Added

- Memory and skill writes and deletes show their change as a diff on the screen and in editors.
- `tool_call.completed` carries `change`: a file, memory or skill's whole text before and after.
- `memory_edit` replaces an exact string in a memory's body, refusing an ambiguous match.
- `skill_edit` replaces an exact string in a skill's body; `[skills] agent_managed` enables it too.
- A memory's `references` name what it depends on; reads and deletes show its backlinks.
- A memory carries a `source`, and `verified: true` on a write records that the fact was checked.
- Search freshness decays from the verification stamp, so a re-verified note ranks as fresh.
- A memory past its `expires` date leaves the index and stays searchable; nothing deletes it.
- `meka memory add` and `PUT /v1/memory/{name}` take the new fields; the export carries them.
- `memory_search` takes `referencing`, `unverified` and `expired` filters, and lists by them alone.
- `meka memory list` and `GET /v1/memory` take the same three filters.
- A description longer than 200 characters is saved with a note in the write result.

### Changed

- `load` (`inline`, `index`, `search`) decides how a memory loads; priority is importance alone.
- A priority-0 memory becomes `inline` on upgrade.
- The memory index counts the search-only and expired memories it leaves out.

### Security

- RUSTSEC-2026-0382: trust in distrusted emSign intermediates (`rustls-webpki` 0.103.16).
- RUSTSEC-2026-0383: an emSign root allowing distrusted intermediates (`webpki-root-certs` 1.0.10).

## [0.82.0] - 2026-10-19

### Removed

- **Breaking:** the Swagger UI at `/v1/docs`; `[serve].docs` serves `/v1/openapi.json` alone.

### Security

- RUSTSEC-2026-0367 through 0369: unsafe permissions and symlinks on extraction (`zip` removed).

## [0.81.0] - 2026-10-18

### Changed

- **Breaking:** `[session].subagent_max_depth` is `[subagents].max_depth`.
- **Breaking:** `[session].send_class` is `[display].send_class`.
- A profile's keys are ordered by how many backends read them, on the page and in the file.

## [0.80.0] - 2026-10-18

### Changed

- On Linux, every process meka starts runs at the highest `oom_score_adj`: OOM kills take it first.
- On Windows, every process meka starts runs in a Job Object capped at the machine's memory.
- A shell command on Windows ends with every process it started, on return, timeout or stop.
- The shell tool's page gives the systemd unit lines that keep a runaway command from ending meka.

## [0.79.0] - 2026-10-18

### Added

- MCP 2026-07-28 is spoken to a server that answers the probe; the others keep `initialize`.
- An elicitation inside a 2026-07-28 tool call's answer is put to the user and the call retried.
- `mcp_resource_subscribe` is refused when a 2026-07-28 server's acknowledgment leaves the URI out.
- `GET /v1/mcp` and the screen's `/mcp` picker show the protocol version a connected server speaks.

### Changed

- A legacy stdio MCP server is spawned twice on its first connect: once for the probe, once to talk.
- Session archives are `format_version` 15; a 0.78 archive is read as it is.

### Fixed

- A reconnect dropped every resource subscription the model had made; they are made again.
- An MCP server's progress notifications reach the screen; the token meka listened on never matched.
- A stdio MCP server still connecting when meka exited outlived it; the connect ends and it dies.
- The screen dropped text typed into an MCP elicitation form within 350 ms of its opening.

## [0.78.0] - 2026-10-18

### Added

- `POST /turn` takes `detach`: the request is only the trigger, and the turn runs for the session.
- A detached JSON request answers `202 Accepted` at admission with the turn record and `Location`.
- `GET /v1/sessions/{id}/turns/{turn_id}`: one turn, the resource a detached request names.
- Session capability `answers_prompts_on_return`: a prompt nobody attends waits for the client.
- A turn stopped because its client left ends with `reason: "abandoned"`, on its row as well.
- The conversation tools take a session: a sub-agent's, or any session at `unrestricted`.
- `session_list` and `session_search`: the sessions an agent may read, and which of them said what.
- Profiles take `fallbacks`: when one cannot serve a turn, the next profile listed does.
- `GET /v1/profiles` carries each profile's `fallbacks`.
- `/errors/provider-exhausted`: a quota or billing refusal, its reset relayed as `Retry-After`.
- A turn's record and its terminal event carry `profile` when a fallback profile served the turn.
- `[serve] inbox_retry_ceiling`: how long a queued inbox item is retried; `"0s"` fails it at once.
- `inbox.deferred`; `inbox.failed` carries `error`; a waiting item shows `not_before`, `last_error`.
- An inbox item shows `retry_until`; its `last_error` is a Problem Detail, kept once given up on.
- A replayed inbox `Idempotency-Key` answers the item's `not_before`, `last_error` and `failure`.
- `message.appended`: the message a turn opens with, on the feed, typed as `GET /messages` types it.
- A client joining a feed mid-turn is handed the turn's opening message after its `turn.started`.

### Changed

- **Breaking:** a blocking `POST /turn` holds its turn: a dropped request stops it after the grace.
- **Breaking:** a fire or an outcome report opening a turn is `message.appended`, not a `notice`.
- **Breaking:** a blocking `POST /turn` lists the message the turn opened with first in `messages`.
- A report riding a client's or an inbox turn is announced on the feed as the opening's block.
- A detached request's `Idempotency-Key` is committed at admission; a replay gets the same `202`.
- A 402 or a 429 naming a quota or the subscription window is `provider-exhausted`, not retried.
- A fallback must match its profile's `vision` and have a window and request cap no smaller.
- A turn on a `vision = false` profile is refused before sending while the session holds an image.
- An inbox turn retries only when waiting can help; a stated reset pulls the next attempt earlier.
- Session archives are `format_version` 14; a 0.77 archive is read as it is.

### Fixed

- The screen draws an inbox item another client posted when the model reads it, as a replay does.

## [0.77.0] - 2026-10-16

### Added

- `openai-chat-completions` shows the reasoning an endpoint streams as thinking and keeps it.
- Profiles take `deferred_tools = "native" | "append"`: how a request carries unloaded tools.
- Under `native`, deferred tools are declared once and a `tool_load` rewrites no prompt cache.
- `[mcp].deferral` and a server's `deferral`: `deferred`, `eager` or `hidden`; `mcp add --deferral`.
- `meka mcp tools` and `GET /v1/mcp/{name}/tools` state how each tool ships: `loading`.
- A tool result may carry a `tool_reference` item on a `native` profile, in the API and SSE feed.

### Changed

- Session archives are `format_version` 12; a 0.76 archive is read as it is.
- Official Anthropic and OpenAI endpoints and both subscriptions default to `native` deferral.
- The first request of every live session after this upgrade rewrites its prompt cache once.
- The `claude-subscription` backend matches Claude Code 2.1.301.
- `tool_load` and `tool_search` leave the request and the context block when nothing is deferred.
- `openai-responses` and `chatgpt-subscription` let the model call several tools in one round.
- The YAML frontmatter parser is `yaml_serde`, the YAML organization's maintained `serde_yaml` fork.

### Fixed

- `openai-chat-completions` sends `reasoning_content` back, as DeepSeek's thinking mode requires.
- A sub-agent whose scope holds only deferred tools gets them declared outright and can call them.
- A Responses stream's error frame reports its cause, and the ChatGPT backend's overload is retried.

## [0.76.0] - 2026-10-15

### Added

- `agent_spawn` takes `working_directory`: where a sub-agent works and where its paths resolve.
- `agent_spawn` takes `additional_workspace_directories` and `additional_readable_directories`.
- A spawn result and the context block state a sub-agent's scope: its directories and permission.
- `--additional-readable-directory` names what a run reads beyond its workspace, repeatable.
- `[permissions].network = "none"` cuts confined commands and `web_fetch` off the network.
- `agent_spawn` takes `network`: `none` narrows a sub-agent, and its scope lines say so.
- `[web].refuse_private_destinations` refuses a fetch of a loopback, private or link-local host.
- A finished background task reaches a running turn at its next tool-round boundary.
- The session feed carries `task.reported` when a running turn reads a background outcome.
- `GET /messages` types what meka relays: `inbox`, `scheduled` and `background_report` blocks.

### Changed

- **Breaking:** `agent_spawn` loses `writable_roots` and `readable_roots`; stored specs convert.
- **Breaking:** a sub-agent reads what its spawn states, else what its parent reads.
- **Breaking:** a `permission` above the parent's is refused by name rather than clamped.
- **Breaking:** `--writable-root` is `--additional-workspace-directory`.
- **Breaking:** `memory export --dir` is `--directory`.
- **Breaking:** `[shell].readable_paths` is `[shell].additional_readable_directories`.
- **Breaking:** `[skills].extra_paths` is `[skills].additional_directories`.
- **Breaking:** session JSON and the HTTP API name `working_directory`, not `cwd`.
- **Breaking:** `additional_roots` is `additional_workspace_directories` in the export archive.
- **Breaking:** the session export format is 11; an older archive is converted on import.
- **Breaking:** the store's `sessions` table renames `cwd` and `additional_roots_json` on open.
- **Breaking:** `meka account usage`, `whoami` and `stats` name the account; `--profile` is gone.
- **Breaking:** the three account views no longer print `profile`, and need no profile at all.
- An `agent_spawn` list needs `working_directory`; refusals name every directory; repeats merge.
- A sub-agent spawned with a list runs at its parent's level unless `permission` lowers it.
- Every line the screen says in its own voice is capitalized; a replay uses the live wording.

### Fixed

- A confined read refuses a path outside the boundary the same way whether or not it exists.
- A boundary refusal names the path as given; a symlink is judged where it leads, as an open is.
- A `scratchpad` redirect leaves a refusal or an error inline; a command's output is still saved.
- A resumed screen shows an inbox item as the labeled prompt it was, never meka's header as typed.
- A resumed screen says a scheduled fire or a background report as a stage direction, not a prompt.

### Security

- RUSTSEC-2026-0346 through 0349: four TLS flaws, including a downgrade attack (`rustls` 0.23.46).

## [0.75.0] - 2026-10-14

### Added

- `[permissions].confine_reads` confines reads below `unrestricted` to the roots, as writes are.
- On Windows `confine_reads` holds for the file tools only, and startup says so.
- `[shell].readable_paths` names what a confined command may read beyond the system directories.
- `agent_spawn` takes `readable_roots`: directories a sub-agent may read but not write.
- `readable_roots` confines a sub-agent's reads even with `confine_reads` off; `[]` is refused.
- A sub-agent handed `readable_roots` runs at `workspace` unless its call asks for less.
- `agent_spawn` takes `allow_servers` and `allow_tools`: the sub-agent sees only those; deny wins.
- Skill roots from `[skills].extra_paths` stay readable where reads are confined.
- The context block names the readable roots when reads are confined.

### Changed

- The status row shows the context gauge by default, after the profile, from the first frame.
- The status row's `profile` fact is the name alone; `model` is its own fact, off by default.

## [0.74.0] - 2026-10-14

### Added

- The screen closes each turn with a row saying when it ended and how long it took.
- `[display].turn_end_summary` picks that row's facts: the time, the duration, the tokens used.
- `[session].turn_retention` deletes turns past a window once compaction has summarized them.
- The model is told the turn window; each turn's context block dates where its record starts.

### Changed

- **Breaking:** a one-shot run prints only the model's last text block, as markdown source.
- A tool call starts with its summary and a thinking block collapsed; both expand on demand.
- `[session].retention` also runs hourly while `meka serve`, `meka acp` or the screen stays up.

### Removed

- **Breaking:** `[display].tool_params`, `[display].max_width` and `[thinking].show_content`.
- **Breaking:** `[display].show_token_usage`; list `usage` in `turn_end_summary` instead.

### Fixed

- A code line wider than the screen folds at the edge instead of being cut off there.
- A tab in a code block, a command or a tool's output is drawn as four columns, not dropped.
- A failed call's label, a call's progress line and the usage row stay within the screen's width.

## [0.73.0] - 2026-10-12

### Changed

- **Breaking:** `meka session delete` is `meka session remove`, the verb every other command uses.

## [0.72.0] - 2026-10-12

### Added

- An interactive screen: the conversation fills the terminal and you type while the agent works.
- Enter mid-turn steers the agent by default, or queues a followup or interrupts; Alt+S cycles.
- A working row above the composer: a spinner, what the agent is doing, the seconds, Esc to stop.
- Bare `/permission`, `/profile`, `/skill`, `/memory`, `/task`, `/schedule` and `/mcp` are pickers.
- `meka -r` alone or `/resume` picks a session from a list; `/resume <id>` switches in place.
- A thinking block or a tool call expands and collapses; a call that changed a file shows a diff.
- Older turns load as you scroll up, however long the session; `↓ back to bottom` returns.
- The mouse expands on click, copies on drag, and scrolls; `[display].mouse` turns it off.
- Ctrl+V attaches the clipboard's image to the next prompt; a pasted image path attaches the file.
- `/log` shows the recent log lines at every level, whatever `-v` lets onto the transcript.
- A status row under the composer; `[display].status_row` picks its facts and their order.
- `[session].send_class` sets what Enter does mid-turn by default.

### Changed

- **Breaking:** interactive mode needs a terminal; a pipe is refused and `--oneshot` named.
- **Breaking:** the screen draws the answers; stdout carries them only under `--oneshot`.
- **Breaking:** the approval answers are picked, by cursor, key or number; `always` is `a`.
- `-r` takes its session optionally: with nothing after it, meka asks which, from a list.
- A session's title keeps 200 characters of the first message, up from 80; the picker fills its row.
- A command the turn would have to wait on is refused while a turn runs; stop the turn first.
- A command's answer opens in a panel over the composer; Esc closes it.
- `!command` output is captured into the transcript rather than taking the terminal; Esc kills it.
- One register on the screen: a glyph in column 0, text at column 2, the terminal's own colors.
- A one-shot run colors from the terminal's palette, and writes the markdown as written to a pipe.
- `/mcp` no longer reports credentials whose server is gone; `meka mcp list` still does.

### Removed

- **Breaking:** `/history` and `/clear`; scrolling up is the history and the screen is the session.
- **Breaking:** `[display].render_mode`, `input_style`, `newline_*` and `resume_show_recent`.
- **Breaking:** `[display].show_path_in_prompt` and `show_context_in_prompt`; see `status_row`.
- **Breaking:** `--render-mode` and `MEKA_RENDER_MODE`.

### Fixed

- A failed turn is reported once; the stream's own error line no longer repeats the host's.
- A list whose items are separated by blank lines keeps its bullets rather than reading as prose.
- A long checklist item and an MCP server's URL wrap rather than being cut.
- A home directory reached through a link still shortens to `~` on the status row and in lists.
- A client turn is no longer refused as in flight while the server's poller only looks for work.

## [0.71.0] - 2026-10-07

### Added

- A turn's `images` take `{"hash": ...}` for an image the session's history holds; no re-upload.

### Changed

- **Breaking:** a hole in a feed is a `feed.gap` event, not a `notice`; see the upgrade guide.
- A feed reader that falls behind is caught up from the replay ring rather than told to re-attach.

### Fixed

- A running sub-agent's stream no longer answers 409 once its parent has begun a streaming turn.

## [0.70.0] - 2026-10-07

### Added

- Turns are a resource: `GET /v1/sessions/{id}/turns` lists them with source, outcome and usage.
- `last_turn` on a session record is its latest turn, whichever host ran it.
- Each message on `GET /messages` carries the `turn_id` of the turn that added it.
- `GET /messages` answers with an `ETag`; `If-Match` on rewind and fork refuses a changed view.
- `conversation.rewound` on the session feed, and `revision` on every terminal event.
- `approvals_pending` on a session record counts the prompts parked on it.
- `permission_resolved` says how a parked prompt closed; `permission_required` has `expires_at`.
- A prompt a sub-agent's call parks names the sub-agent in `subagent_id`.
- A running sub-agent's id answers `GET /v1/sessions/{id}/stream` with its own read-only feed.
- `GET /v1/stream`, the server feed: every change to a session record, across sessions.
- A session's own feed carries `session.updated` when its record changes.
- `GET /v1/sessions` filters by `parent`, `profile`, `pinned` and `updated_since`.
- `GET /v1/tasks` lists every session's background tasks; a backgrounded spawn names its sub-agent.
- `GET /v1/memory?q=<words>` finds what the agent's own memory search would, with the snippet.
- A session archive carries its turns and checklists; one an older meka wrote still imports.
- The checklist: a turn cannot end while an item the agent committed to is open; see the docs page.
- `checklist` on a session record and `checklist.updated` on the session feed carry the open items.
- `turn.nudged` on the session feed carries the message that sends the model back to its work.
- A steer sent while a reply is being nudged rides the nudge instead of waiting for a tool round.
- `GET /messages` shows the message that sent the model back to work as a `nudge` block.

### Changed

- **Breaking:** a blocking turn's `messages` is the whole turn; `final_text` and `tool_calls` go.
- **Breaking:** `last_turn_at` and `used_percent` are gone; see the upgrade guide.
- **Breaking:** `turn_id` on `GET /messages` is the turn's id; the label moved to `turn_label`.
- **Breaking:** `vision` moved from `GET /v1/info` to each entry of `GET /v1/profiles`.
- **Breaking:** `GET /v1/sessions/{id}/schedule` is now `GET /v1/schedule?session=<id>`.
- **Breaking:** deleting a job or a task over HTTP takes the full id, not a prefix.
- **Breaking:** `subagent.activity` is gone from the HTTP feed; read the sub-agent's own feed.
- **Breaking:** the stream route on a sub-agent not running here is 409 `subagent-not-running`.
- **Breaking:** the `todo_*` tools are `checklist_add`, `checklist_edit` and `checklist_read`.
- **Breaking:** checklist items have ids and are edited one at a time; a cancel needs a reason.
- **Breaking:** the per-turn context no longer carries the checklist; compaction copies it.
- A sub-agent its parent is running reports `turn_in_flight: true` on its record and in listings.
- A parked approval prompt waits out `stream_reattach_grace` after its last attender leaves.
- The REPL announces a task's report or a scheduled fire as a stage direction, not as the prompt.
- A compaction checkpoint can read the checklist but no longer edit it.
- The store migrates on open behind the usual backup: a turns table, the renamed tools, nudges.
- Upgrade `rusqlite` to 0.40 (SQLite 3.53.2) and `croner` to 4; the cron grammar is unchanged.
- Upgrade `agent-client-protocol` to 2.2, `rmcp` to 3.5, reedline to 0.52 and `utoipa` to 6.

### Fixed

- Turn labels on `GET /messages` no longer count a tool round's results as a new turn.
- A rewind, a turn label and a sub-agent's turn count no longer treat a nudge meka wrote as a turn.
- Session search no longer finds a session by the words of a nudge meka wrote.

## [0.69.0] - 2026-10-03

### Added

- `cache_control = false` on an `anthropic-messages` profile withholds the moving cache breakpoint.

### Changed

- A provider reply, or one streamed event, larger than 64 MiB ends the request with an error.

### Fixed

- Provider and login requests no longer follow redirects, so a credential stays at its endpoint.
- A Ctrl+C as a one-shot run turns to wait for its background tasks is answered, not dropped.

## [0.68.1] - 2026-09-30

### Changed

- The Windows sandbox no longer warns that it cannot hide meka's store; see the shell page.
- A warning printed between two prompts takes a row of its own and spends neither `[display]` blank.
- Reasoning shown with `show_content` resumes behind a second `Thinking...` after a warning cuts in.

## [0.68.0] - 2026-09-29

### Added

- `turn.started` carries `source: "compaction"` for the checkpoint turn `POST /compact` runs.
- `schedule.fired` carries `status: "not_run"` for a job whose session could not be opened.
- `interleaved_thinking = false` on an `anthropic-messages` account withholds the beta header.

### Changed

- **Breaking:** `headers_helper` resolves beside `config.toml` or absolute, never on `PATH`.
- **Breaking:** an unset or malformed `${VAR}` in an MCP server's `url` or `args` refuses it.
- **Breaking:** `[serve]` values take `${VAR:-default}` and no longer take `$$` for a literal `$`.
- **Breaking:** `GET /v1/sessions/{id}/stream` needs `sessions:w` to load an evicted session.
- **Breaking:** `meka account whoami --format json` carries `auth.expires_at` as RFC 3339.
- A session expires as a tree: a sub-agent is kept with a kept root and taken with an expired one.
- Deleting a session locks its sub-agents too, and is refused while another process runs one.
- `DELETE /v1/sessions/{id}` answers 409 while a scheduled or background turn holds the session.
- Below `unrestricted`, `file_read` and `file_search` refuse a process's own `/proc` entries.
- `file_read` and `file_search` reach a skill's bundled files in meka's own store at every level.
- `session list -n 0` and `session search -n 0` show every session, as `history list -n 0` does.
- `session import` refuses an archive whose timestamps are not RFC 3339.
- `--format` ahead of a subcommand is refused rather than ignored.
- A flag's help lists the values it takes, and `mcp add --auth` names them for an unknown kind.
- Refusals by `mcp`, `schedule`, `background`, `memory` and `skill` no longer read as config errors.
- `mcp add`, `remove`, `enable` and `disable` refuse a write that leaves `config.toml` unreadable.
- `[background] max_tasks = 0` is refused at startup while `enabled = true`.
- An MCP tool whose name sanitizes to one already taken is skipped, with a warning.
- An unreadable scheduled job warns once per process and can still be canceled by its id.

### Fixed

- `POST /compact` runs on the session's recorded profile and finishes after the client hangs up.
- `show_content = true`: `Thinking...` appears as reasoning starts, not a paragraph later.
- A stopped turn no longer resets the context reading to zero; the last measurement stands.
- `/rewind` forgets the files the model had read, as a compaction does, so a later edit re-reads.
- A steer that landed during a tool round no longer counts as a turn in `agent_list` or `/history`.
- A corrupt message row no longer hides its session from listings and resumes.
- A large tool output spilled to the scratchpad no longer replaces an earlier entry under its name.
- A tool that panics fails its call instead of leaving the session's next request rejected.
- A `shell_execute` gate that times out kills its command instead of leaving it running.
- A command admitted as sandboxed is refused, not run bare, when no backend can confine it.
- Ctrl+C while a one-shot run waits for a background task stops the task and records it.
- Subscription token refreshes no longer race each other into a login prompt, in one process or two.
- An MCP call's reconnect is bounded and stops on Ctrl+C; a server still connecting says so.
- MCP error text no longer quotes a URL's query; the HTTP MCP routes keep the reason in the log.
- `mcp add` probes the server's URL with its `${VAR}` expanded, never with the literal.
- An inbox item whose session's profile does not resolve waits; an unreadable item is withdrawn.
- Inbox items delivered beside another process's write are no longer redelivered by a rewind.
- A scheduled job that completed as `meka serve` shut down is not fired again on the next start.
- A feed reader no longer holds `meka serve`'s shutdown to the drain timeout; DELETE ends its feed.
- An invalid `?cursor=` on `GET /v1/sessions` answers 422 naming the cursor, not 500.
- ACP notices for a failed scheduled or background turn carry only what a request would.
- On Windows, a skill name with a drive prefix (`C:..`) is refused.
- The pre-migration backup is synced to disk before the previous one is removed.

## [0.67.0] - 2026-09-28

### Changed

- The `claude-subscription` backend matches Claude Code 2.1.284.
- The session archive format is now version 6. Archives from 0.59 on still import.

## [0.66.0] - 2026-09-27

### Changed

- A command may print 64 MiB across stdout and stderr; past that it is stopped and told why.
- A command killed at its timeout or the output bound keeps everything it printed in its result.

### Removed

- Command-output capture files and the cache directory; a large output lives in the scratchpad.
- The Landlock shell's private temporary directory; a tool that needs one wants Bubblewrap.

## [0.65.0] - 2026-09-26

### Added

- Bubblewrap shells also run inside Landlock on kernel 6.12+, closing sockets bwrap leaves open.
- Landlock hides meka's config and credential store from a sandboxed shell.
- A shell sandboxed by Landlock gets a private temporary directory, named by `TMPDIR`.
- `bubblewrap-landlock` pins Bubblewrap with the Landlock layer inside, failing closed without it.

### Changed

- **Breaking:** Landlock alone needs ABI v9 (kernel 7.1); older kernels need Bubblewrap at `read`.
- The Landlock fallback warning names what it cannot stop: file mode, owner and timestamp changes.
- A kernel with Landlock built in but disabled at boot is reported, with the `lsm=` remedy.
- **Breaking:** session archives are `format_version` 5, every field required; older ones convert.
- **Breaking:** compaction `source` is `checkpoint` or `summarizer`; `checkpoint_text` is gone.
- A checkpoint that ends without submitting a summary falls back to the summarizer.
- Compaction copies the most recent messages received into the summary; search skips the copies.
- Every summary has four sections: rules, commitments and their state, facts, next action.
- When messages are copied, they take a third of the verbatim budget from the kept recent rounds.
- **Breaking:** `file_read` and `scratchpad_read` take `start` and `end` lines, counted from 1.
- A scratchpad read returns what fits by default, ends on a whole line, and names the next line.
- A windowed file read always ends with the range shown and the file's line count.

### Fixed

- A file read window ending in a blank line no longer misreports the lines it showed.

## [0.64.1] - 2026-09-25

### Fixed

- A sub-agent's prompt no longer repeats the environment context its turn already carries.

## [0.64.0] - 2026-09-24

### Added

- Sessions have a title of their own, shown by every listing in place of the first message's words.
- Pinned sessions are listed first on every surface, newest pin on top, ahead of the recency order.
- Session search finds a conversation by its words, from the command line and over the HTTP API.
- Standing instructions can take more files, such as a project's `AGENTS.md`, named in the config.

### Changed

- A title or a pin leaves `updated_at` alone, so `meka -c` and the listing order do not change.
- The retention sweep and `meka session delete --older-than-days` spare pinned sessions and parents.
- The first launch builds the session search index over every stored conversation (upgrade guide).
- Memory and session search fold every diacritic, so `viet` finds `Việt`.

### Fixed

- Memory search answers a query that mixes Chinese, Japanese or Korean with other scripts for both.

## [0.63.0] - 2026-09-23

### Changed

- **Breaking:** an inbox item's `source` is absent from the API when the client sent none.
- An inbox item posted without a `source` names nobody in its header instead of the token's label.
- The per-turn context block carries only what changes; standing rules move to the system prompt.
- `[Context budget]` names the auto-compaction ceiling instead of restating the policy each turn.
- The system prompt states how the harness works; conduct and persona are the instructions file's.

## [0.62.0] - 2026-09-23

### Changed

- `claude-subscription` matches Claude Code 2.1.280, its login scopes included.
- `meka profile add` suggests `claude-opus-5-5` for a profile on a Claude account.
- `meka profile add` suggests `gpt-6-astra` for a profile on an OpenAI account.
- Claude requests default to 128000 output tokens under adaptive thinking, up from 64000.
- `claude-subscription` sends `medium` effort when the profile sets none, in place of `high`.
- The context ceiling defaults to 85% of the window, leaving room for the larger reply.
- Claude subscription turns ask for thinking summaries by default, in place of token counts.

### Fixed

- An ACP tool call for a shell command titles itself with the whole command, not a cut one-liner.

## [0.61.0] - 2026-09-19

### Added

- `memory_read` accepts a character offset to continue reading long notes.

### Changed

- Agent guidance is shorter and states search limits, image support, and one-shot delivery rules.
- Context summaries prioritize active work, constraints, and commitments over completed history.

### Fixed

- Agents retain live memory, tool, and execution guidance across compaction.
- Sub-agents receive current tool, skill, memory, and permitted MCP server guidance.
- Checkpoints and background notices name only tools that are registered.
- Loading a tool no longer suggests calling one the level refuses.
- Bulk skill updates stay within the same context budget as the initial index.

## [0.60.0] - 2026-09-18

### Added

- `tool_search` finds a tool by keyword, deferred ones included, and whether your level allows it.

### Changed

- **Breaking:** every built-in is now `<noun>_<verb>`: nine names change; see the upgrade guide.
- **Breaking:** `todo` is now `todo_write`, `todo_edit` and `todo_read`, one operation each.
- Stored sessions, sub-agent restrictions, tasks, job gates and 0.59 archives convert on first open.
- The per-turn deferred-tool listing is bounded, so a large MCP server costs less context.
- `tool_load` suggests the right name for a near miss and lists keyword matches for a bare word.
- `tool_load` says whether your permission level allows a call to the tool it loaded.

### Fixed

- Sub-agents can now find and load the MCP tools they hold; they were never told about them.
- `agent_delete` refuses a sub-agent that is still running instead of deleting it mid-run.
- A turn whose session was deleted while its images decoded is refused instead of running.
- `PATCH /v1/sessions/{id}` naming `cwd` or `profile` holds the session, so no turn starts under it.
- A canceled turn no longer waits for a provider error reply whose body never arrives.
- `web_fetch` stops when the turn is canceled instead of waiting for the server or its timeout.
- `[serve] max_concurrent_turns` now covers inbox, scheduled and background-outcome turns.
- `[schedule] max_jobs` holds under concurrent creates.
- `file_read` past its ceiling keeps a window's leading blank lines and reports the right range.
- `file_read` no longer holds a line larger than its ceiling in memory before refusing it.
- Token usage from a turn's completed rounds is kept when a later round fails or it is canceled.
- `web_fetch`'s `limit` counts characters as documented, not bytes.
- An MCP elicitation is declined, not guessed, when two sessions have calls in flight on one server.

## [0.59.0] - 2026-09-18

### Changed

- **Breaking:** meka is licensed under AGPL-3.0-or-later; earlier releases stay under MIT.
- **Breaking:** Problem `type` URIs moved to `https://meka.run/errors/`.

## [0.58.0] - 2026-09-17

### Added

- `[serve] cors_allowed_origins` lets a web application call the API from a listed origin, or any.

## [0.57.0] - 2026-09-17

### Added

- `GET /v1/info` reports the scopes the calling token holds.
- A feed reader that opens the stream with `attend=true` is asked to approve gated calls.
- The `turn.started` a feed synthesizes for a client attaching mid-turn names the turn's source.
- `tool_call.output_delta` streams a running command's output on the feed ahead of its result.
- `subagent.activity` shows on the parent's feed which tool a sub-agent is running.

### Changed

- `PATCH /v1/sessions/{id}` changes the level and approvals during a turn; `cwd` and `profile` wait.

## [0.56.0] - 2026-09-16

### Changed

- `agent_followup`, `agent_steer` and `agent_delete` take any prefix unique among the sub-agents.

### Fixed

- `meka tool list` showed `execute_command` at `unrestricted` where sessions run it at `read`.

## [0.55.0] - 2026-09-16

### Added

- A session inbox: `POST /v1/sessions/{id}/inbox` hands the agent a message without waiting.
- A `steer` item reaches a running turn at its next round boundary; a `followup` waits for it.
- An `interrupt` item cuts the answer being streamed, keeps what arrived, and the turn carries on.
- An item on an idle session opens a turn of its own; one that keeps failing is dropped in an hour.
- `GET` and `DELETE` on the inbox, `inbox_pending` on the session, `Idempotency-Key` on the row.
- `inbox.delivered`, `inbox.failed` and `inbox.withdrawn` on the feed; the first two as webhooks.
- `POST /v1/sessions/{id}/cancel` takes a `turn_id` and refuses to stop any other turn.
- `agent_steer` sends a sub-agent a message it reads at its next step, or on the next follow-up.
- `agent_steer` takes `interrupt: true` to cut the answer a sub-agent is writing.
- `agent_followup` on a sub-agent still running says so and points at `agent_steer`.

### Changed

- **Breaking:** `GET /v1/sessions/{id}/stream` is the session feed across turns; it no longer ends.
- **Breaking:** a session that has not streamed yet opens its feed instead of answering 404.
- Every SSE event carries `turn_id` and `session_id`; `turn.started` says who started the turn.
- Scheduled fires and background-outcome turns appear on the session feed as they run.
- A session with a live feed subscriber is not evicted for idleness.
- Resuming a session reads only the conversation since its last compaction, so it opens fast.
- The store gains an index on message kinds; the migration runs on open behind the usual backup.

### Fixed

- `openai-chat-completions` dropped user text sent beside tool results; it now follows them.

## [0.54.1] - 2026-09-15

### Fixed

- `/status` and the usage line report cache hits on the OpenAI backends, which read 0% before.
- A `chatgpt-subscription` conversation hits the prompt cache on every request, not one in four.

## [0.54.0] - 2026-09-13

### Changed

- The store's tables, columns and indexes follow one naming rule; the upgrade renames them in place.
- The `provider_credentials` view the 0.46 upgrade left in the store is dropped.
- **Breaking:** a background task reports `tool` and `scratchpad_entry` on the HTTP API and webhook.
- **Breaking:** a memory's creation stamp is `created_at` over HTTP and `created` in an export.
- **Breaking:** a session archive holds `scratchpad_entries`, not `tool_outputs`, as format 3.
- `mekabox` instructs the agent not to create memories or scheduled jobs unless asked.

## [0.53.0] - 2026-09-13

### Added

- `/status` shows how many times the session has been compacted, in the REPL and under ACP.

### Changed

- Every request carries the whole conversation; the ceiling and compaction are its only bound.
- **Breaking:** `mekabox` lives at `scripts/mekabox`, no longer under `contrib/container/`.

### Removed

- **Breaking:** `[session].context_messages` is gone; delete the key or the config is refused.
- **Breaking:** no container image is published anymore; `mekabox` runs the host binary instead.

### Fixed

- A conversation past 200 messages no longer loses its oldest turns without a summary.
- Context usage climbs to the ceiling and compacts instead of falling as history slid out.
- Thinking with no Claude signature is left out of a Claude request instead of sent unsigned.
- The context gauge after a compaction or rewind counts the last request's system prompt and tools.
- The context-overflow error over HTTP and ACP no longer claims a compaction ran when none did.

## [0.52.0] - 2026-09-12

### Added

- `[session] context_ceiling_percent` sets where auto-compaction fires and whole reads stop.

### Changed

- Auto-compaction fires past 90% of the context window instead of 80%.
- Auto-compaction also runs between two tool rounds of one turn, not only between turns.
- A compaction cuts a turn larger than the verbatim budget at a round, keeping its latest rounds.
- A compaction inside a turn quotes the request being answered after the summary, as written.
- A resumed session checks its first turn against the occupancy last measured, not an estimate.
- A rewind forgets the occupancy the session recorded, so a resume does not compact against it.
- A whole `scratchpad_read` is cut at the context ceiling and says where to continue.
- `context_check` reports headroom to the ceiling, net of what this round's whole reads took.

### Fixed

- A `scratchpad_read` reply is never spilled back into the scratchpad it was read from.

## [0.51.0] - 2026-09-12

### Changed

- A whole reply is never timed out; a dead connection is found by TCP and HTTP/2 keepalives.
- Sub-agents follow their parent's `--no-stream` and `display.stream` setting.

### Fixed

- A reply over five minutes in the making no longer fails a `--no-stream` turn or a compaction.
- Canceling a turn drops a reply the provider is still generating, instead of waiting for it.

## [0.50.0] - 2026-09-11

### Added

- `meka account list` and `meka profile list` flag an account whose `backend` meka does not know.

### Changed

- **Breaking:** `meka tools` is `meka tool`, so the catalog is `meka tool list`.
- **Breaking:** the REPL's `/tasks` is `/task`, with the same `show` and `cancel` forms.
- Every listing fits 120 columns: a name you retype is shown whole; the description takes the rest.
- One vocabulary for listings: `Permission`, `Status`, `Priority`, `yes`/`no`, `enabled`/`disabled`.
- `skill get`, `memory get`, `account whoami` and `stats` print aligned `label: value` lines.
- `meka instructions path` is a `Path`/`Exists` table rather than tab-separated lines.
- Plain listings are for reading; a script should take `--format json`, whose shapes are unchanged.

### Removed

- The tool count `meka mcp tools` printed under its table.

### Fixed

- `/help` keeps every description in one column, whatever the length of a command's argument hint.
- A listing row that ends in an empty cell no longer carries trailing spaces.

## [0.49.0] - 2026-09-10

### Added

- `[display].show_session_id_on_resume = false` hides the banner a resumed session prints.

### Changed

- A resumed session announces itself as `Resuming session:` rather than `Continuing session:`.

### Removed

- The priority distribution `meka memory list` printed under its table.

## [0.48.0] - 2026-09-09

### Added

- HTTP turns may withdraw an unanswered message: `options.unanswered_message`, `keep` by default.
- A failed or canceled HTTP turn carries `message_withdrawn`, whether its message is still there.
- `meka account rename` and `meka profile rename` rename in place.

## [0.47.1] - 2026-09-08

### Changed

- `agent_spawn` says it refuses a `profile` while the choice is off; otherwise internal cleanups.

## [0.47.0] - 2026-09-08

### Added

- `[subagents].agent_chosen_profile` lets the spawning agent choose the profile a sub-agent runs on.
- `agent_spawn` takes `profile`, a configured profile the sub-agent runs on and keeps on follow-ups.

### Changed

- `claude-subscription` logs in and refreshes at Claude Code 2.1.263's endpoints, with its scopes.

### Removed

- **Breaking:** `search_web` is gone. Add an MCP search server instead; the upgrade guide names one.

## [0.46.1] - 2026-09-08

### Changed

- `/status` prints the profile and its account on their own lines, the backend beside the account.
- Falling back to Landlock logs one warning: why, what it gives up, and the pin that silences it.
- The Windows and Landlock ABI warnings are one clause each; the shell page holds the detail.
- A pinned `landlock` sandbox backend no longer warns that it cannot hide meka's store.

## [0.46.0] - 2026-09-08

### Added

- `meka account` (`add`, `login`, `list`, `remove`) manages the accounts that log in and bill.
- `meka profile` (`add`, `set`, `use`, `list`, `remove`) manages the profiles that pick a model.
- `migrate-0.45-to-0.46.py`, a release asset, converts a 0.45 `config.toml`, dry-run by default.
- A profile's `max_request_bytes` caps requests on every backend; old images are redacted to fit.
- `[display].stream` sets whether answers stream; `--no-stream` keeps turning it off for one run.
- `-p -` reads the first turn's prompt from stdin, to end of input.
- `--oneshot --format json` prints the turn as one object: text, tool calls, usage and stop reason.
- `--format json` on every `list` and `show` command, printing the HTTP API's record shapes.
- With `approvals` on, a tool call above the session's level is put to the user instead of refused.
- `[permissions].approvals` is what a new session starts with.
- `/approvals`, `PATCH /v1/sessions/{id}` and the ACP `approvals` option set it for a session.
- The REPL approval prompt takes `always` and `never`, which answer for that tool for the session.
- The HTTP `permission_required` event carries `input`, the call's arguments.
- An HTTP SSE `progress` event relays MCP `notifications/progress` for a running tool.
- A `turn.canceled` event carries `reason: "sse_lag"` when a slow consumer stopped the turn.
- `read_count` on HTTP memory records, and `read_only_hint_declined` on `GET /v1/mcp/{name}/tools`.
- Every HTTP operation's OpenAPI entry names the scopes that admit it and lists its 500 response.
- ACP permission requests carry `rawInput` and a JSON content block with the call's arguments.
- ACP relays compactions, failed scheduled turns and declined elicitations as `[meka]` chunks.
- `scratchpad_merge` takes an optional `prefix` that selects every own entry starting with it.
- `search_contents` takes a `limit` of 1 to 100 matches; a `scratchpad` target still lifts the cap.
- `agent_spawn` takes `writable_roots`, bounding a sub-agent's writes within the parent's reach.
- MCP `initialize` names meka as the client and declares elicitation support to the server.
- Images are stored once, keyed by content hash, and shared across sessions; exports carry them.
- `GET /v1/sessions/{id}/blobs/{hash}` serves a stored image's bytes.
- A store whose tables lag its version is refused, naming the `-wal` file a copy may have left.
- Cargo features: `serve` (default) for the HTTP API, `mock-provider` for the test provider.

### Changed

- **Breaking:** `[providers.<name>]` splits into `[accounts.<name>]` and `[profiles.<name>]`.
- **Breaking:** `default_provider` is `default_profile`.
- **Breaking:** a 0.45 `config.toml` is refused at startup until the script converts it.
- **Breaking:** config durations are strings like `"30d"`; `_seconds` and `_days` keys are gone.
- **Breaking:** `[mcp].strict` is `default_required` and `[thinking].budget_tokens` is `budget`.
- **Breaking:** `redact_thinking` is `thinking_display`, one of `updates`, `summarized`, `redacted`.
- **Breaking:** `MEKA_MCP_STDIO_CONCURRENCY` and `MEKA_MCP_HTTP_CONCURRENCY` are gone.
- `[mcp].stdio_concurrency` (3) and `[mcp].http_concurrency` (20) replace them; zero is refused.
- **Breaking:** `MEKA_MCP_TOOL_TIMEOUT` takes a duration such as `10m`, not milliseconds.
- **Breaking:** an unknown permission level in `config.toml` is a parse error, not a warning.
- `meka profile add` no longer sets `default_profile`; a lone profile is the default.
- `meka profile set` refuses a thinking key on a backend without thinking.
- `client_id` and `oauth_token_url` are omitted on a backend that ignores them, and warn if set.
- A `chatgpt-subscription` `base_url` must be an origin or end in `/backend-api/codex`.
- **Breaking:** the prompt is `-p, --prompt`; there is no positional prompt.
- **Breaking:** `--provider` is `--profile`, long form only; `-p` is the prompt.
- **Breaking:** flag values such as `--permission read` and `--format json` refuse case variants.
- **Breaking:** `mcp add --auth` takes `oauth`, `client_credentials` or `client_credentials_jwt`.
- Markdown exports separate a user's words from an image placeholder and mark a wordless turn.
- `meka account login` and `meka mcp login` print the OAuth URL instead of opening a browser.
- `meka session show` labels the title `title` (was `opening`).
- `meka session export` writes the file atomically and owner-only, as `memory export` does.
- An empty listing says `No <nouns>.` on stderr; the `show` commands align their fields alike.
- **Breaking:** tool calls show their real names (`read_file`, not `ReadFile`) on every surface.
- Refusals read the same on every host, e.g. `no profile named 'x' (configured: a, b)`.
- Messages use American spelling and quote names in single quotes, keys and commands in backticks.
- Timestamps print in local time with the UTC offset; listings no longer print unlabeled UTC.
- Sizes in tool results, notices and `/status` print as MiB, KiB or B to one decimal.
- Lost writes, failed sandbox restrictions and capture fallbacks warn instead of logging at debug.
- The REPL's approval prompt is headed `[approval]` instead of `[ask]`, matching the switch.
- The read-mode sandbox hides meka's own directories; Landlock and Windows warn that they cannot.
- `write_file` and `edit_file` refuse a target inside meka's own directories at `workspace`.
- Reads, searches and `scratchpad_load_file` refuse meka's own directories below `unrestricted`.
- **Breaking:** `/provider` is `/profile`.
- REPL notices are colored by level, and the REPL echoes a scheduled job's prompt before its reply.
- Every REPL slash command prints to stderr, like `/status`; the model's answers stay on stdout.
- **Breaking:** `provider` is `profile` on `POST`, `PATCH` and every response of `/v1/sessions`.
- **Breaking:** `GET /v1/providers` is `GET /v1/profiles`; rows carry `account` and `backend`.
- **Breaking:** `GET /v1/health/ready` reports `profile_configured` (was `provider_configured`).
- **Breaking:** a stopped turn's SSE terminal event is `turn.canceled` (`/errors/turn-canceled`).
- An HTTP permission request stays answerable for 30 minutes (was 60 seconds), as on ACP.
- Every optional HTTP API field is omitted when absent, never `null`; `display_summary` included.
- A request body that fails to parse is answered `invalid <endpoint> request body: <diagnostic>`.
- `POST /v1/sessions/{id}/turn` with `options.skill` and an empty `message` runs the skill alone.
- Answering a permission request on a session not in memory is 404 instead of loading the session.
- `[serve].relay_provider_errors` governs `meka acp` as well as the HTTP API.
- **Breaking:** ACP's `provider` config option is `profile`.
- **Breaking:** a refusal the ACP caller can act on answers `InvalidParams`, not `InternalError`.
- **Breaking:** ACP `session/set_config_option` refuses a profile switch while a turn is in flight.
- **Breaking:** ACP tool call and permission titles read `<tool name> <argument>`.
- An ACP prompt refused because the session is busy says what holds it and to retry.
- **Breaking:** `conversation_search` takes `is_regex` (was `regex`).
- **Breaking:** `conversation_read` takes `limit` (was `count`).
- **Breaking:** `find_files` takes `glob` (was `pattern`).
- **Breaking:** `fetch_url` takes `limit` (was `max_length`).
- **Breaking:** `agent_followup` and `agent_delete` name the sub-agent by `id` (was `agent`).
- The `todo` tool writes `canceled` and still accepts `cancelled`.
- **Breaking:** a scheduled job runs at its session's level, never at the host's `--permission`.
- **Breaking:** a gate's `is` test is spelled `not_empty` (was `not-empty`); stored jobs convert.
- A `schedule.fired` webhook reports a stopped turn as `canceled`, not `failed`.
- `meka schedule show` reports a job whose session's level is disabled as withheld, not as unknown.
- A scheduled fire that finds its session busy waits for the next sweep, on every host alike.
- A gate may call a tool that needs `read` or less, not only one that needs exactly `read`.
- Only `meka mcp login` runs the OAuth flow; a host marks a server with no credential as failed.
- `anthropic-messages` sends no one-hour cache TTL or beta; `claude-subscription` keeps both.
- `claude-subscription` matches Claude Code 2.1.263.
- **Breaking:** an image block in session messages and exports carries a `hash`, not its bytes.
- **Breaking:** per-turn context is a typed `turn_context` block ahead of a user message's `text`.
- **Breaking:** a session export archive names its `profile`, and its `format_version` is 2.
- **Breaking:** a stopped background task's `status` is `canceled`, stored rows included.
- A session that recorded no level adopts `[permissions].default` when the store migrates.
- The session title is the first user words, cut at 80 characters, everywhere it appears.
- A session's `cwd` and the `cwd` listing filter are both canonicalized, on every host.

### Removed

- **Breaking:** `meka provider`; `meka account` and `meka profile` replace it.
- **Breaking:** the positional profile on `account usage`, `whoami` and `stats`; use `--profile`.
- **Breaking:** the one-letter levels (`n`, `r`, `w`, `u`) on `--permission` and `MEKA_PERMISSION`.
- **Breaking:** the aliases `rich` (`termimad`), `text` (`--format plain`) and `md` (`markdown`).
- **Breaking:** the `ask` permission level; an `ask` session migrates to `none` with approvals on.

### Fixed

- `mcp list`, `account list` and `memory list` put notes on stderr, so stdout is only the table.
- `meka account add --api-key-stdin` refuses an empty stdin by name, as `mcp add` does.
- `meka account` reports a failure like every other command instead of exiting mid-run.
- `meka profile add` cannot overwrite a profile another process added meanwhile.
- `meka memory edit` and `meka skill add --edit` help name `$VISUAL`, then `$EDITOR`, as tried.
- A failed one-shot turn waits for a command it detached instead of leaving the child untracked.
- Command-output captures that fall back to the temp directory are swept there too.
- A tool call nobody can approve is denied and named on every host, not reported as canceled.
- A detached call that would be refused anyway is no longer put to the user for approval first.
- `always` and `never` approval answers survived `/fork`; the copy starts with nothing remembered.
- Ctrl+C at the REPL approval prompt cancels it, and a bare Enter afterward no longer approves.
- A session whose recorded level is disabled warns and starts at the default, on every host.
- `--permission` on a resume that fails to start leaves the session's recorded level as it was.
- `/rewind` with an argument that is not a count says so, instead of rewinding one turn.
- `/clear` clears the terminal on stderr, so a redirected stdout no longer receives the escapes.
- A Ctrl+C between turns no longer counts as the second press that stops background tasks.
- `/mcp reconnect` without a server name says so instead of reporting an unknown command.
- A Ctrl+C during `/compact` prints `(interrupted)` instead of an error.
- `/status` counts image redactions, checkpoints and summaries included; it always showed none.
- A line padded with zero-width characters no longer holds the REPL for minutes while wrapping.
- Wrapping a tool argument to one or two rows produced one row more than the budget allowed.
- A log line relayed to the REPL never blocks, which could hang the shell.
- Ctrl+C while a turn waits for MCP servers cancels the turn instead of being lost.
- The Windows sandbox warning says a workspace root above meka's directories can write them.
- **Breaking:** a `[web]` or `base_url` misconfiguration answers a sanitized 500, not a 422.
- **Breaking:** a session lock meka cannot open answers 500, not a 409 blaming another process.
- **Breaking:** meka's own request-ceiling refusal is 422 `request-too-large`, not 502 `provider`.
- **Breaking:** `GET`/`PATCH /v1/sessions/{id}` answer 404 or 500, never 200 with `profile: ""`.
- **Breaking:** `POST /v1/sessions/{id}/schedule` with scheduling disabled answers 404, not 422.
- `GET /v1/sessions/{id}/messages` shows a repaired image or tool result as the model sees it.
- `DELETE /v1/sessions/{id}` refuses a session another meka process holds with 409, not a delete.
- `GET /v1/sessions?limit=0` returns one session rather than an empty page with no cursor.
- A permission answer at a sub-agent's id is 422 `session-not-drivable`, as documented, not 404.
- An empty or malformed turn body on a busy session is refused as 422 rather than 409.
- A retry of a long turn is told its request is in flight instead of getting `turn-in-flight`.
- A session response omits `permission` for a row with no level, as documented, not `""`.
- SSE lag is typed `sse-lag` with `level` and `text`; `stream-detached` carries `turn_id`.
- HTTP skill refusals name the skill and keep the skills directory path out of the body.
- A `[web]` client meka cannot build fails startup on every host, not the first turn of a session.
- `[web].ca_cert_file` goes through `~` expansion like every other path setting.
- Opening a store another process holds no longer stalls the server's other requests.
- ACP `session/new` deletes the row it created when the session cannot be built or locked.
- ACP `session/new`, `load`, `resume` and `fork` refuse a `cwd` that is not an existing directory.
- ACP `session/load` and `resume` no longer rewrite a session's `cwd` and roots before refusing it.
- ACP no longer puts provider bodies, MCP reasons or store paths in a failed turn's `error.data`.
- ACP `session/close` cancels the session's detached tool calls, as the HTTP delete already did.
- The ACP shutdown drain cancels a prompt admitted but not yet published.
- An image on an ACP prompt is judged against the session's profile, not the process default.
- `edit_file` refuses an empty `old_string`; with `replace_all` it rewrote the whole file.
- `scratchpad_save_file` refuses an existing file without `force`; its description said otherwise.
- `scratchpad_save_file` refuses a target it cannot stat instead of overwriting it as absent.
- `scratchpad_read` documents `offset` and `limit` as bytes, snapped to character boundaries.
- `search_contents` counts files it could not read in its "skipped" note.
- `todo` accepts the universal `scratchpad` parameter instead of refusing the call.
- `context_compact` cannot be detached with `background: true`; it fired against a later turn.
- A memory or skill name under 64 characters but over 64 bytes was refused for its length in bytes.
- A sub-agent's `scratchpad` parameter refuses an inherited entry's name instead of shadowing it.
- `agent_spawn` refuses mistyped restrictions rather than spawning an unrestricted sub-agent.
- `agent_spawn` with `scratchpad: null` keeps the sub-agent id in its result.
- A refused `agent_followup` no longer leaves the sub-agent on the new profile.
- A sub-agent spawned while its parent auto-compacts no longer switches the parent's thinking off.
- A sub-agent's activity line no longer goes blank for the rest of the run after an internal error.
- A scheduled gate honors a live session's level even when the level's row write failed.
- A session row the scheduler cannot read grants nothing; it fell back to the host's level.
- A scheduled job whose gate tool or session is unreachable keeps its occurrence for a later sweep.
- A scheduled fire or outcome delivery that reaches a closed session is deferred, not run.
- A scheduled fire cut short by the shutdown drain is deferred without a `failed` webhook first.
- A cancel that lands as a compaction, scheduled fire or outcome delivery starts is honored.
- A delivery webhook's veto on outcomes riding a scheduled fire is logged instead of discarded.
- A gate's shell probe stops at the parse limit instead of buffering everything until its timeout.
- A gate whose stderr exceeds the cap is drained instead of dying on `SIGPIPE` before it answers.
- `meka schedule list --session` reports an unknown session id as such, not as a config error.
- An MCP server whose `headers` or `env` name an unset variable is refused, not sent `${VAR}`.
- An MCP server with stored credentials no longer fails because the OAuth callback port is busy.
- A failed `meka mcp login` restores the credential it replaced.
- A pasted OAuth callback URL decodes form encoding like the listener does.
- `meka mcp add --eager-load-tool` reaches `config.toml`; it was accepted, reported, and dropped.
- An MCP elicitation declined for want of a prompt was only logged; every host now raises a notice.
- An MCP tool called during a compaction sends its progress and elicitations to the right session.
- `openai-chat-completions` sends `max_completion_tokens` from the profile only, never a guess.
- A Chat Completions `error` mid-stream fails the turn instead of committing the partial answer.
- A Chat Completions tool call whose id arrives late is kept, and tool messages drop `is_error`.
- A Chat Completions stream closing after `finish_reason` without `[DONE]` completes, not fails.
- A mid-stream error with a numeric `code` is retried as that status; `"error": null` is benign.
- A Responses `error` frame ends the turn with its reason instead of retrying as truncated.
- A non-streaming Responses answer cut by `max_output_tokens` is kept with its usage, not lost.
- An Anthropic-protocol gateway sending `data:` frames without `event:` lines is read, not retried.
- The cache breakpoint lands on the last block actually sent, after trailing thinking is stripped.
- A `chatgpt-subscription` turn sent two `Content-Type` headers, which the backend refused.
- A ChatGPT subscription refresh that returns no id token keeps the account id it already had.
- A ChatGPT subscription `base_url` whose host name contains `codex` is routed by its path.
- `meka account usage` with a `base_url` ending in `/backend-api/codex` finds the usage endpoints.
- A rejected subscription token gets one refresh and retry before `meka account login` is named.
- Two requests refused with one subscription token share a refresh; the second no longer fails.
- A failed credential save no longer spends a retired refresh token an hour later.
- A stored subscription credential stays refreshable after an upgrade changes the stored shape.
- A `claude-subscription` device id is resolved at startup; the first request could block on it.
- An image the request budget redacts stays redacted, so later requests keep the cache prefix.
- A request still over the ceiling after redaction drops attachments and retries; it used to fail.
- The text that streamed before a connection died is kept in the conversation and the store.
- A partial answer kept after a mid-stream failure is stored after its prompt, not before it.
- A thinking-only round shows its reasoning under `--no-stream`, as it does when streaming.
- A tool round whose save fails keeps its results in the conversation and warns the store lags.
- A compaction after a repaired resume no longer leaves the first messages above the summary.
- A compaction inside a turn no longer writes the prompt twice.
- A conversation of four messages or fewer keeps its unanswered prompt verbatim when compacted.
- An automatic compaction canceled before summarizing no longer pays for a summary it discards.
- A permission level lowered during a checkpoint compaction stops its next tool call.
- A refused prompt no longer swallows background task reports; they ride the next admitted turn.
- A background task whose outcome write fails is retried once, then marked `failed`, not `running`.
- `meka -r <id>` under `[session].retention` no longer deletes the session it was asked to resume.
- A session resumed while the retention sweep runs survives it.
- HTTP and ACP forks refuse a source another process holds, or one mid-turn, instead of copying it.
- A failed fork or export leaves no lock file behind, and a fork that cannot be read back fails.
- An HTTP fork cannot lose its copy to a concurrent `meka session delete --all`.
- `meka serve` and `meka acp` keep statistics per session, so a resume continues its totals.
- Atomic writes sync the parent directory after the rename, so a crash cannot lose the new file.
- An interrupted one-shot run exits 130 instead of 0; `--format json` still prints its report.

## [0.45.1] - 2026-09-04

### Fixed

- Canceling a turn in Zed or another ACP editor no longer cancels the next prompt you submit.
- A stop in an ACP editor with nothing to stop is discarded, rather than canceling a later prompt.

## [0.45.0] - 2026-09-04

### Added

- `meka session show <id>` prints one session in full, including its whole id.
- `meka schedule show <id>` prints one job untruncated: full prompt, gate command, and session.
- `/tasks show <id>` prints one background task in full, including its whole id and outcome.
- `/schedule show <id>` prints one job in full, so a gate reads without leaving the REPL.
- `GET /v1/sessions/{id}/tasks` reports `announced_at`, absent when nobody has been told yet.

### Changed

- Every command taking a session, job or task id accepts any unique prefix of one.
- Listings shorten an id to what distinguishes it on screen; each `show` prints it in full.
- `meka schedule list` names the session each job wakes, and fits 120 columns instead of 186.
- `meka schedule list` shows how long until a job next fires, rather than an absolute timestamp.
- `meka session list` fits 120 columns instead of 158, spending the width on a longer preview.
- `/tasks` fits 120 columns instead of ~138, bounding the tool name and elapsed time.
- Canceling a background task costs no turn; its report rides your next turn or a job's.
- Under `[thinking].show_content`, reasoning streams as it arrives instead of landing in one lump.
- Reasoning follows `display.render_mode`, in dark gray throughout, so emphasis shows as bold.
- The one-line thinking preview styles its markdown too, rather than printing the markers.
- A shown thinking block has no height limit; asking to see the reasoning asks to see all of it.
- Showing reasoning costs a turn its retry on a transient failure, rather than sending it twice.
- **Breaking:** SSE `thinking.delta` sends one chunk per event; concatenate them for the block.
- **Breaking:** `meka session delete` refuses ids given with `--all`, as `--older-than-days` does.

### Removed

- **Breaking:** the `silent` render mode, which suppressed the answer and kept every bit of chrome.
- `meka schedule list` drops its `When`, `Check` and `Held` columns; `schedule show` carries them.

### Fixed

- A turn that did not stream now shows its reasoning; `--no-stream` displayed none at all.
- A block ending on a paragraph break no longer doubles the blank line before whatever follows it.
- No meka command panics when the reader stops reading; `meka … | head` exits cleanly throughout.
- A stdout that cannot take the output fails the command; a reader that hung up does not.
- meka prints no blank line against your shell prompt, above its first line or below its last.
- `Leaving session:` and the background-task notice below it are no longer split by a blank line.
- `task.finished` fires when a task ends, so an interrupted one is announced even if unreported.
- An empty id prefix matches nothing, instead of canceling the only job or task in the session.
- An uppercase id prefix resolves a job or task, as it already resolved a session.
- A background outcome is no longer discarded unread when the turn that would report it cannot run.
- `meka session delete` exits non-zero when a session it was asked to delete was not deleted.

### Security

- `meka session list` sanitizes its preview and timestamp cells, which reached the terminal raw.
- `/tasks` sanitizes the command line and result excerpt it renders, which were passed through raw.
- `meka mcp tools` sanitizes the server-chosen tool name, which reached the terminal raw.

## [0.44.4] - 2026-09-02

### Changed

- Editing config locks the config directory, so no `.config.toml.lock` is written on Unix.
- A skill store is claimed by locking its directory, so no `.meka-store.lock` is written on Unix.
- File locks use `std::fs::File`, so meka no longer depends on `fd-lock` directly.

## [0.44.3] - 2026-09-01

### Changed

- `context_compact` runs before the next step, so the turn that asked continues on the summary.
- A turn acts on one `context_compact` request; a second in the same turn is ignored.

### Fixed

- Stopping a turn stops a compaction it asked for, instead of replacing the window regardless.
- An interrupt during an emergency compaction is reported as a stop, not a context overflow.

## [0.44.2] - 2026-08-31

### Fixed

- A store meka refuses to migrate is named by path, instead of an unlocatable "this store".
- `failed to open database` and `failed to initialize schema` name the store they are about.

## [0.44.1] - 2026-08-31

### Removed

- The compat error for `meka -c <uuid>`, retired in 0.37.0; the id now reads as a prompt.

### Fixed

- A thinking signature sent on `content_block_start` is kept, unbreaking tool calls via OpenRouter.
- `newline_after_prompt` now also separates the `Continuing session:` banner from replayed history.

## [0.44.0] - 2026-08-31

### Added

- A session records the provider profile it runs on; resume, export and import all restore it.
- A session's context window, vision flag and `max_output_tokens` come from its own profile.
- `meka provider set <name> <key> <value>` edits one profile setting, leaving the rest intact.
- `provider add` gains flags for every remaining profile field, so any profile is one command.
- `/provider`, `PATCH /v1/sessions/{id}` and ACP `set_config_option` move a session's profile.
- `POST /v1/sessions` takes `provider`; session bodies and `meka session list` report it.
- `meka provider login --api-key-stdin` rotates an API key without rebuilding the profile.
- `meka mcp login --auth-token-stdin` / `--client-secret-stdin` set or rotate a server's secret.
- `meka mcp get` reports which credentials a server holds and the host its OAuth grant names.
- `[serve] relay_provider_errors` controls whether a 502 carries the provider's error text.
- New problem types: `/errors/provider-unavailable` and `/errors/session-not-drivable`.
- A turn whose repair did not help points at `/rewind` before it fails.

### Changed

- **Breaking:** a run selects a profile with `--provider`; nothing overrides a field inside one.
- **Breaking:** the REPL and `--oneshot` resume at the session's recorded permission level.
- **Breaking:** `meka acp` and `meka serve` refuse `-c` and `-r`, which name one run's session.
- **Breaking:** a sub-agent's conversation is driven only by `agent_followup`, never by a host.
- **Breaking:** resume, load, fork and PATCH refuse a sub-agent on every host, before it writes.
- **Breaking:** a fork of a sub-agent is a sibling under the same parent, not a new root.
- **Breaking:** a session carrying spawn terms is refused even when its parent did not survive.
- **Breaking:** a scheduled job is refused on a sub-agent session, naming the one to use instead.
- **Breaking:** `isolated` scheduled jobs are gone; every job fires in the session that created it.
- **Breaking:** MCP `auth_token` and `client_secret` move out of `config.toml` into the database.
- **Breaking:** `meka mcp add` drops `--auth-token` and `--client-secret`; use the `-stdin` forms.
- **Breaking:** `meka mcp logout` clears every stored credential, not only the OAuth tokens.
- **Breaking:** `GET /v1/info` drops `provider` and `model`; `GET /v1/providers` reports both.
- **Breaking:** a 502 carries the provider's response as `provider_response`, formerly withheld.
- **Breaking:** a pre-migration backup supersedes the previous one; the copy 0.43 left is deleted.
- **Breaking:** `/cd` with no argument returns to meka's launch directory, not `$HOME`.
- A session whose recorded profile is not configured is refused by name, never silently redirected.
- A profile's credential is checked when a session first needs it, not when a host starts up.
- Existing sessions adopt `default_provider` when the store is brought forward.
- `--provider` and `--permission` on a resume repin the session.
- `provider add` and `set` refuse a setting the backend never sends, instead of writing it.
- `thinking_budget` is per profile; `[thinking].budget_tokens` remains the fallback.
- Profile keys have one canonical order, shared by the config file, `-h` and the docs.
- `meka provider remove` warns when it clears `default_provider` and how many sessions it strands.
- `meka provider list` flags an unresolvable `default_provider` and a credential it cannot read.
- `meka session import` refuses an archive with no profile when nothing can supply one.
- `meka -c` resumes the newest top-level session, skipping a sub-agent that ran more recently.
- `POST /v1/sessions/{id}/rewind` works on a sub-agent and on a dormant session.
- `GET /v1/health/ready` reports a provider as configured when any profile is.
- A stored MCP bearer and an `[auth]` block are mutually exclusive; the block wins.
- `meka mcp add` refuses a name that still holds a credential, rather than reusing it.
- A failing provider call is attempted three times rather than four, with 1s then 2s of backoff.
- A provider's `Retry-After` is honored up to 60 seconds, where it was capped at 15.
- A 502 from `meka serve` relays the upstream's `Retry-After`, capped at an hour.
- Notes meka writes into a conversation are prefixed `[meka harness]`, not `[meka]`.
- `/provider` lists one profile per line with its backend; `/status` follows the config's order.
- An MCP meta-tool's indicator names the resource or prompt it acts on, not the server.
- Ctrl+C and background-task notices read as annotations: `(interrupted)`, in yellow.
- Warnings and refusals state the outcome and the remedy, without the mechanism behind them.

### Removed

- **Breaking:** `--model`, `--base-url`, `--thinking` and `--thinking-budget`.
- **Breaking:** `meka session list --long`, along with the columns it showed.

### Fixed

- A provider call that got no usable response is retried with backoff instead of ending the turn.
- A 429 or 5xx from an OAuth token endpoint is retried instead of killing the turn in progress.
- A 5xx or 429 whose body mentions the context window is retried, not treated as an overflow.
- A 5xx that outlives every retry re-sends unchanged, then degrades the turn's content.
- A retry sequence starts no new attempt after five minutes, so a hung call is not tried again.
- A `Retry-After` the provider gave is no longer discarded when reading its response body fails.
- A 400 from a usage or history probe no longer classifies as a malformed turn.
- `meka serve` answers 502 rather than 500 for a retryable, mid-stream or overflow failure.
- A context overflow answers `/errors/context-overflow`; a client stops retrying what cannot fit.
- `meka serve` answers 503 `/errors/mcp-unavailable`, not 500, when a required MCP server is down.
- An image whose bytes do not decode is refused when read, not sent for the provider to choke on.
- A truncated or corrupt JPEG is refused; the shared decoder accepted one cut to a tenth.
- A too-large image says so when converting, rather than reporting itself as corrupt.
- A refused text-only tool exchange is emptied in place; it used to break every later turn.
- A failed emergency compaction restores the degraded content instead of stranding it.
- Compaction retries a transient provider failure instead of reporting it as a context overflow.
- Ctrl+C ends a compaction waiting to retry, rather than sitting out the provider's `Retry-After`.
- The degrade notice names `meka session export --format json`, which still holds what it removed.
- A degraded tool result carries the flag the call reported, instead of always claiming success.
- A provider's rejection text cannot forge `[meka harness]` inside the note that carries it.
- `meka provider add` destroyed every profile when `providers` was written as an inline table.
- `provider add` wrote a negative integer for a setting above `i64::MAX`, making config unreadable.
- `provider add --client-id` minted the grant as the default client, so refresh always failed.
- The OpenAI API-key backends took an OAuth token they could never refresh, failing at its expiry.
- The OAuth mint posts to the profile's `oauth_token_url`; only refreshes honored it before.
- A rejected OAuth refresh names the profile to run `meka provider login` on.
- `--api-key-stdin` no longer lets a prompt eat the piped key, and is refused for browser logins.
- A resume is no longer blocked by an ambiguous `default_provider` it does not use.
- A rotated provider credential reaches a running `meka serve` instead of being ignored until exit.
- `PATCH /v1/sessions/{id}` naming the recorded profile re-syncs a diverged live agent.
- `agent_followup` records the profile its worker was built on, so its row stops naming another.
- A sub-agent spawned during an ACP mid-turn repin recorded a profile it was not running on.
- Spawning a sub-agent of a session that no longer exists returned an id with no row behind it.
- A write aimed at a sub-agent is refused before its lock is taken, so it cannot answer 409.
- `session import` and `session fork` stop printing a `meka -r` that is refused when run.
- `POST /v1/sessions/{id}/schedule` refuses an imported worker instead of failing on every fire.
- A scheduled job can always cancel itself from the turn it wakes; an isolated fire could not.
- A broken scheduled gate stops being reported once another host has evaluated it successfully.
- An MCP reconnect re-lists tools and re-reads instructions, instead of keeping the old set.
- `meka serve` and `meka acp` defer MCP tool schemas; both shipped every one on every request.
- The REPL's `/skill` completion follows skills the agent adds or deletes mid-session.
- `/cd` records the working directory on the session row, and a resume reopens there.
- `[display]` blank lines bracket everything between two prompts: failures, slash commands, wakes.
- `newline_after_prompt = false` is no longer ignored from the second turn onward.
- A failed turn's partial answer prints in its own turn, not under the next prompt.
- A second Ctrl+C and mid-turn log lines print through the console, not onto the thinking row.
- `/history` replays a built-in's argument; nineteen of them replayed as a bare tool name.
- `context_compact`'s indicator shows its instructions, where it showed no argument.
- `meka tools list` shows the `agent_*` family as rows, replacing a note that named wrong keys.
- A failed migration keeps the pre-migration copy it was about to supersede.
- A store a 0.44 dev build renumbered past `mcp_credentials` has the table restored on next open.

## [0.43.0] - 2026-08-26

### Added

- A scheduled job's gate can call a read-only tool, MCP or built-in, instead of a shell command.
- Gate conditions `matches` (regex) and `at` (a JSON pointer, tested empty / not-empty / changed).
- A job that cannot fire is marked and explained on every listing, `GET /v1/schedule` included.
- The agent is told when a job stops being able to fire, or becomes able to again.
- `[schedule] claim_lease` sets how long a host's claim on a due occurrence is good for.
- meka migrates its own store on open, in one transaction; no upgrade from 0.42 on needs a script.
- An existing store is copied beside itself before a migration touches it, and the copy is kept.

### Changed

- **Breaking:** a gate is now `check` plus `when`; `command` and `fire` are gone (see Upgrading).
- **Breaking:** `GET /v1/schedule` renders a gate as `check`/`kind`/`when`, not `command`/`fire`.
- **Breaking:** a due job is leased rather than consumed, adding three `scheduled_jobs` columns.
- A store from an older release than 0.42, or from a newer meka, is refused by name and left alone.
- A tool gate is authorized at the tool's own level, so gating no longer demands `unrestricted`.
- A gate's authority is re-resolved at fire time, tool level included, not trusted from creation.
- A gate refused for an unknown or non-read-only tool is a 422, not a 403; no token or level helps.
- `schedule_list` shows a tool gate's arguments and its kind; other listings show the kind only.
- A session at `none` accepts no new scheduled job over HTTP, since none of them could ever fire.
- A job whose delivery fails three times is parked and reported, instead of retried forever.
- A new meka icon replaces the old one for agsh.

### Fixed

- A session at `none` no longer fires scheduled jobs; the woken turn could not act or cancel.
- A one-shot job held back for permission is kept, not deleted; its gate was never evaluated.
- Canceling a job a sweep removed first reports a miss; both doors used to report success.
- A host that crashes mid-delivery no longer loses the occurrence, or for a one-shot the whole job.
- A cancellation issued while a job is delivered is no longer undone when the host hands back.
- `meka schedule list` no longer lets a job's prompt carry a terminal escape into the table.

## [0.42.2] - 2026-08-25

### Fixed

- Docs and HTTP auto-deny notices still named `write`, the permission mode retired in 0.42.0.

## [0.42.1] - 2026-08-24

### Changed

- Tool descriptions, per-turn context and CLI output are shorter; `-h` fits 80 columns again.

### Removed

- The dedicated message for the retired `write` permission mode; it reads as any unknown mode.
- The startup warning naming memory files left behind in the config directory.

### Fixed

- The agent no longer tells a chat or API user to press Shift+Tab; refusals name the level only.
- `/help` named a permission mode that does not exist and omitted two that do.
- Docs misstated permission modes, serve scopes, scratchpad tools, provider headers and defaults.
- Docs understated the read-mode environment allow-list, which passes TLS-trust variables.

## [0.42.0] - 2026-08-24

### Added

- `workspace` permission: writes confined to the workspace roots, reads still unrestricted.
- `--writable-root <PATH>` adds a directory to the workspace, repeatable; no config key.
- Windows confines the shell at `workspace` with a restricted token and ACEs released on exit.
- A workspace root at or above a masked directory (`/tmp`, `/run`) is refused with a warning.
- Memory search is ranked and tiered: several phrasings at once, word endings, typos, CJK.
- Memories take tags, a stamped `recorded` date, and render priority-0 bodies in full each turn.
- `meka memory export`, `edit`, `verify` and `add --tag` manage the store by hand.
- Memory files left in the config directory are reported at startup, naming the importer.
- `skill_search` greps every installed skill; `skill_write` / `skill_delete` let the agent author.
- `[skills].extra_paths` scans further directories for skills, read-only and never created.
- Skills read the spec's `license`, `compatibility` and `allowed-tools`, and keep every other key.
- Compaction runs a checkpoint turn first, so the agent saves what must outlast the summary.
- `/compact <instructions>`, `context_check` and `context_compact` steer and inspect compaction.
- `openai-responses`, a backend for the OpenAI Responses API, authenticated with an API key.
- `[providers.<name>].thinking` picks the wire encoding: `adaptive`, `budgeted`, or `off`.
- HTTP: compact, rewind, export and import sessions, and report context occupancy.
- HTTP: manage scheduled jobs, background tasks, skills and memory, behind four new scopes.
- HTTP: rejoin a turn's SSE stream with `Last-Event-ID`, and see compaction as it happens.
- `[[serve.webhooks]]` posts signed, content-free notifications for turns, tasks and jobs.
- `trust_read_only_hint` refuses an MCP server's `readOnlyHint`, keeping the tool out of read mode.
- `meka mcp add --auth-token-stdin` / `--client-secret-stdin` keep secrets out of `ps` and history.
- `[display].tool_params` and `[display].max_width` control tool-call and terminal rendering.
- `[schedule].max_consecutive_fires` interleaves one session's due backlog with other sessions'.

### Changed

- **Breaking:** permission `write` is retired; use `workspace` (confined) or `unrestricted`.
- **Breaking:** `workspace` is enabled by default, so Shift+Tab reaches it before `unrestricted`.
- **Breaking:** ACP `additionalDirectories` and `--writable-root` are writable at `workspace`.
- **Breaking:** `ask` runs the shell unsandboxed and unscrubbed: writes anywhere, full environment.
- **Breaking:** a gate needs `unrestricted`; `workspace` used to authorize one and no longer does.
- **Breaking:** `[shell].sandbox = false` now refuses the shell rather than unconfining it.
- **Breaking:** Landlock requires ABI v3; below it `truncate(2)` was unmediated. Use Bubblewrap.
- **Breaking:** `every = "..."` fires on its own grid; jobs that silently ran slow now run on time.
- **Breaking:** memories are rows in the database under `MEKA_DATA_DIR`, not files in the config.
- **Breaking:** a config-directory backup no longer captures memories; back up the data dir.
- **Breaking:** `memory_search` takes `queries` (a list) instead of `pattern`, and drops regex.
- **Breaking:** `GET /v1/memory` carries `recorded_at` and `tags`, drops `skipped`, 404s cleanly.
- **Breaking:** a written `SKILL.md` conforms to the Agent Skills spec: `name`, then `metadata`.
- **Breaking:** a skill name must follow the spec and match its directory, or it is skipped.
- **Breaking:** the `skill` tool is now `skill_read`; config entries naming `skill` go stale.
- **Breaking:** `meka skill add` swaps `--version` and `--author` for a repeatable `--metadata`.
- **Breaking:** `meka skill add --from-file` needs the `name` the spec makes mandatory.
- **Breaking:** `meka skill get` and `list` change columns; `get` prints every `metadata` key.
- **Breaking:** `claude-api` → `anthropic-messages`, `claude-oauth` → `claude-subscription`.
- **Breaking:** `openai-api` → `openai-chat-completions`, `openai-codex` → `chatgpt-subscription`.
- **Breaking:** HTTP `GET /v1/providers` reports the new backend names in each profile's `type`.
- **Breaking:** `[thinking].enabled` is retired; the per-profile `thinking` mode replaces it.
- **Breaking:** pre-4.6 Claude profiles need `thinking = "budgeted"`; the default is now adaptive.
- **Breaking:** `--thinking` takes `adaptive`, `budgeted` or `off` rather than a boolean.
- **Breaking:** unset `effort` sends no tier, so the provider's own default applies.
- **Breaking:** an unset context window is 1000000, not a guess from the model name.
- **Breaking:** `claude-subscription` matches Claude Code 2.1.241; unset `effort` now sends `high`.
- **Breaking:** a stdio MCP server gets a curated environment; declare its secrets in `env`.
- **Breaking:** deleting a session another meka process has open is refused, not silently done.
- **Breaking:** ACP's sticky options read "Always allow any `<tool>`", matching their real scope.
- **Breaking:** `/v1/docs` and `/v1/openapi.json` are off unless `[serve].docs = true`.
- **Breaking:** an empty list prints its "none found" line on stderr, so stdout stays pipeable.
- `effort` and the thinking encoding are no longer inferred from a model's name, on any backend.
- `agent_followup` never widens a recorded grant, even when the parent has moved sideways since.
- `memory_write` and `skill_write` keep a stored description when the call omits it.
- Memory has no discovery cap and no per-turn walk; the index is one indexed query over FTS5.
- The `[Skills]` index is ordered by priority and capped, then points at `skill_search`.
- An unknown or stale tool name now suggests the built-in it probably meant.
- `[display].input_style` applies on submit; text keeps the terminal's own colors while typing.
- Every built-in tool indicator is PascalCase; whole families used to render as raw snake_case.
- Every rendered line is budgeted whole, so none wraps by default and a cut keeps both ends.
- CLI output that is not requested data moved to stderr or the log, keeping stdout pipeable.
- Building meka needs Rust 1.95, declared in `Cargo.toml` so an older toolchain is refused by name.
- Upgrade `rmcp` to 3.1, reedline to 0.50, `base64` to 0.23, `infer` to 0.22, `termimad` to 0.35.
- The `ask` prompt shows every argument, refuses on Ctrl+D, and ignores input typed before it drew.
- `MEKA_DATA_DIR` must be absolute, and an empty or relative `MEKA_CONFIG_DIR` is ignored.
- A command-output capture is created at `0600` and swept after a day.
- `utoipa-swagger-ui` is vendored, so a build no longer downloads an unpinned, unverified zip.

### Removed

- **Breaking:** in-binary store migration; 0.41 -> 0.42 is a script shipped with the release.
- **Breaking:** `source_url` and `meka skill update`; clone the source into `[skills].extra_paths`.
- **Breaking:** the read-time move of a skill's top-level `version` / `author` under `metadata`.
- **Breaking:** a top-level `priority` is no longer a skill's rank; the release script moves it.
- **Breaking:** reading a bare-string `tool_result` or bare `signature`; the script converts both.
- The model-metadata subsystem: the models-API probe, its cache table, and the window table.

### Fixed

- Every macOS `read` command failed: the Seatbelt profile no longer parses, so nothing ran at all.
- Under bubblewrap a `read` command whose cwd was masked silently ran in `$HOME` instead.
- Landlock allows writing `/dev/null`, so `cmd 2>/dev/null` no longer fails on that backend.
- The bubblewrap probe could strand a `bwrap` if meka died before the sandbox armed its own guard.
- A failed Windows replace could delete the target and the replacement; the content is now rescued.
- A Windows write replaced the target's ACL with the directory's; `ReplaceFileW` now keeps it.
- Windows writes past `MAX_PATH` keep working: the Win32 call re-adds the prefix meka strips.
- `~\path` is expanded on Windows; it was treated as a literal directory named `~`.
- `/cd` on Windows stored a `\\?\` path, which then reached the prompt, the model and the DB.
- Windows dropped an environment variable whose *value* was not valid UTF-8 from the sandbox.
- Two files whose names differ outside UTF-8 shared one temp file, splicing a write into the other.
- A non-UTF-8 path slipped past the hidden-file skip and read as missing to the search tools.
- `find_files` left a trailing `\` on a Windows root, so the glob's separator handling decided.
- File writes are atomic and serialized per path, so a crash or a concurrent edit cannot lose one.
- Store files and roots are created private, and a rewrite no longer re-modes a file or its target.
- `config.toml` writes take an exclusive lock and follow symlinks, so no edit is silently dropped.
- Store writes release their lock before `$EDITOR`; `$VISUAL` and editor arguments are honored.
- `scratchpad_save_file` refuses to replace a file without `force`, and records its write.
- `read_file` discloses every cut, preserves CRLF, bounds itself at 16 MiB, and windows past it.
- Every door said a skill did not exist when its `SKILL.md` was there but would not parse.
- A listed skill can always be deleted. `con`, `two words` and `my:skill` had no way out but `rm`.
- `meka skill add --force` deleted the skill before writing, losing it if the write never happened.
- A skill rewrite alphabetised or re-nested frontmatter keys meka does not model.
- A skill's description and `compatibility` are stored verbatim, not sanitized into the only copy.
- A `SKILL.md` whose closing `---` ends the file was reported as having no frontmatter.
- A memory whose name meka would not write, including one over 64 characters, was unreachable.
- A turn that could not read the memory store told the model every memory had been deleted.
- `memory_search` was case-sensitive, stopped at 100 matches mid-walk, and mismeasured near misses.
- `memory_read` had no size bound, and said nothing for a memory that has only a description.
- Memory text reached the model unsanitized; only descriptions were filtered before.
- A memory's age was its edit time, and a future date read as "today" while sorting first.
- The per-turn memory index was read on every turn even with `[memory] enabled = false`.
- The per-turn diff listed every changed memory by name, unbounded; a bulk change is now counted.
- The `[Memory]` index told the model to call `memory_write` or `memory_search` when disabled.
- `chatgpt-subscription` discarded the encrypted reasoning it asked for; it is now replayed.
- Resuming a `chatgpt-subscription` session under Claude replayed OpenAI's blob as a signature.
- Reasoning was captured only when a summary came with it, losing it on every silent think.
- Reasoning summary sections ran together; each part now starts a new paragraph.
- `/status` shows the context window from turn zero, so a configured window is verifiable up front.
- `[session].context_messages` applies every round; a tool loop cannot carry the window past it.
- Unparseable tool arguments and truncated streams are rejected and retried, not committed as done.
- `--no-stream` shows the model's reply; the blocking path rendered nothing but tool indicators.
- `load_tool` promised a schema "on your next turn" even when every name failed to resolve.
- Shift+Tab stacked a new prompt line once a turn had scrolled the prompt to the screen bottom.
- An unreadable persisted permission was read as the process default, silently; it now warns.
- `[permissions].enabled` naming no usable mode fell back to a *wider* default set than written.
- ACP mode ids parse the way `--permission` does and echo back one of `availableModes`.
- ACP `session/close` and `session/cancel` no longer deadlock or strand an `fs/*` round trip.
- Two hosts on one database both fired every job; an occurrence is now claimed atomically.
- A deferred job's restore overwrote another host's claim, so an occurrence came due twice.
- A database hiccup during a sweep dropped an occurrence and skipped every other job due that tick.
- A one-shot job was destroyed when its gate timed out or failed to spawn, having answered nothing.
- A canceled or retired job left its held-back state behind for the life of a `meka serve`.
- A gate is re-checked against the live permission, runs in its session's cwd, and `list` shows it.
- An `on-change` gate that exits non-zero is reported, not folded into the comparison or refused.
- `cron` parses the documented five fields, and a job whose next fire is years out is kept.
- A session is locked before its row exists, so nothing can sweep or interleave one mid-creation.
- `meka session fork` and `export` copied a conversation mid-turn, producing an unusable session.
- The retention sweep and `session delete --all` skip sessions in use, and say how many.
- Retention spares a session that owns a scheduled job, and its ancestors.
- The lock-file sweep unlinked locks live processes held, letting two attach to one session.
- A first launch racing another for a fresh database could die converting to WAL; it retries.
- `meka serve` evicted a session with a background task running, then swept its own live task.
- `agent_followup` is refused while another process is running a turn on the same sub-agent.
- A streaming turn survives its SSE consumer disconnecting for `[serve].stream_reattach_grace`.
- `meka mcp add` held the config lock across the browser login, hanging every other meka launch.
- MCP servers are closed on exit on every surface, and the close is bounded so it cannot hang exit.
- Every provider, client and MCP round trip is bounded and cancelable; a stall cannot park a turn.
- Shutdown drains in-flight turns, scheduled fires and background tasks instead of abandoning them.
- Blocking work moved off the async runtime, where it stalled other sessions under `meka serve`.
- Ctrl-C is one process-wide listener that escalates; the third press drains before it exits.
- A panic in a GC, scheduler, outcome or prune loop is logged and the next tick runs.
- OAuth callbacks decode `+` as a space, matching the form encoding the redirect actually uses.
- A base URL's trailing slash or version segment no longer reaches the wire doubled.
- A token refresh cannot store a dead credential or overwrite a `provider login` mid-flight.

### Security

- A `bwrap` planted earlier on `$PATH` than the real one unconfined every sandboxed command.
- An MCP tool required at `ask` dispatched with neither a prompt nor a boundary.
- A memory name reached the model unsanitized, so a newline in one forged a `[Memory]` entry.
- A gate kept firing at a level `[permissions].enabled` no longer permits, after a restart.
- Secrets no longer reach a log, a `{:?}`, a 502 body, or the terminal echo at the API-key prompt.
- Streamed model output, MCP text and prompts drop escapes, bidi overrides and carriage returns.
- Skill writes refuse a symlinked path instead of writing outside the store.
- `event-listener` and `memmap2` move to patched releases, and the audit ignore list is gone.
- RUSTSEC-2026-0258: unbounded queueing of empty HTTP/2 DATA frames (`h2` 0.4.19).
- **Known limitation:** a Windows `workspace` command can read meka's memory, credentials included.

## [0.41.0] - 2026-08-13

### Changed

- **Breaking:** `web_search` is now `search_web`.
- **Breaking:** `recall` and `recall_read` are now `conversation_search` and `conversation_read`.
- **Breaking:** MCP meta-tools put the object first: `read_mcp_resource` is `mcp_resource_read`.
- **Breaking:** a `disabled_tools` entry naming a renamed tool stops denying it; update on upgrade.

## [0.40.0] - 2026-08-12

### Added

- `agent_followup` asks a sub-agent another question; it keeps its own conversation.
- `agent_list` reports a session's sub-agents, with each one's turn count and last activity.
- `agent_delete` discards a sub-agent, its scratchpad, and any sub-agents it spawned.
- `agent_spawn` returns the sub-agent's id, so a worker can be reached again.
- `[subagents]` config: `disabled_servers` and `disabled_tools`, withheld from every sub-agent.
- `agent_spawn` takes `deny_servers` / `deny_tools`, unioned with what config already denies.
- A denied MCP server is unreachable through its resources and prompts, not just its tools.
- `agent_spawn` takes `memory: "read"` to grant a worker your memories; the default is none.
- `agent_spawn` takes `instructions: "inherit"` to hand a worker the instructions file.
- Neither grant can exceed what the spawning agent holds, so authority narrows down a chain.
- The `[Memory]` index names memory files that could not be read, with the reason for each.
- A resumed session tells the agent that state a tool held outside the conversation may be gone.

### Changed

- **Breaking:** the `spawn_agent` tool is now `agent_spawn`, matching every other tool family.
- **Breaking:** sub-agents start with no memory and no instructions unless `agent_spawn` asks.
- **Breaking:** Landlock blocks Unix sockets on kernel 7.1+; `docker` and `psql` fail in read mode.

### Fixed

- `[tools].disabled_tools` now applies to the MCP resource and prompt tools, which ignored it.
- `[tools]` no longer warns that `recall`, `schedule_*` or `task_*` match no built-in tool.
- `[tools].allowed_tools` naming an MCP meta-tool now says so instead of silently doing nothing.
- `meka acp` and `meka serve` warn about stale `[tools]` entries; only the REPL did.
- `agent_spawn` ignored a non-string `permission`, silently running the worker unrestricted.
- Sub-agents inherit auto-compaction, so a worker given a large task no longer just fails.
- A compacting sub-agent no longer disables extended thinking for a sibling running beside it.
- `memory_write` without a `body` erased the memory's body; it now keeps what is there.
- `memory_read` on a name whose file exists but will not parse reported it as never written.
- A Landlock setup failure could report the wrong `errno`, since `close(2)` may overwrite it.

### Security

- Read-mode commands under Landlock could write anywhere via `systemd-run`; now blocked on ABI v9+.
- Bubblewrap was never affected: its tmpfs masks already hid the systemd and D-Bus sockets.

## [0.39.0] - 2026-08-12

### Added

- `provider list` and `mcp list` now report stored credentials that no config entry claims.
- A live `Thinking... (150 tokens)` indicator, so redacted reasoning is no longer a silent pause.
- Background tool calls: `background: true` returns a task id and reports the result later.
- A background task always reports back, including as `interrupted` when a restart killed it.
- `[background]` config, off by default, with `enabled` and a per-session `max_tasks` ceiling.
- `task_list` / `task_cancel` tools, a `/tasks` command, and a `[Background]` context section.
- Ctrl+C cancels the turn and leaves background tasks running; a second press stops them.
- `load_tool` accepts an array of names, so several tools off one server cost one round trip.
- An unknown tool name suggests the closest match, allowing for a missing `mcp__` prefix.
- The agent is told when a call sends undeclared arguments or leaves documented parameters unset.
- `[Context budget]` tells the agent its context occupancy and when auto-compaction will fire.

### Changed

- **Breaking:** `[display].render_mode` defaults to `termimad`; set `syntect` for the old look.

### Fixed

- `mcp remove` clears the credential of a server deleted from config by hand instead of refusing.
- `provider remove` no longer reports success for a name with no profile and no credential.
- `edit_file` overwrote a file that changed after the read; it now reports the change instead.
- Under ACP, `read_file` with `regex` searched the file on disk rather than the editor's copy.
- A wrong-typed `scratchpad` argument is refused, rather than silently discarding the output.
- `/mcp <server>:<prompt>` with an unknown server hung the REPL instead of drawing a new prompt.
- `termimad` hard-wrapped redirected output to a 50-column fallback instead of not wrapping.
- `[display]` blank-line spacing now brackets slash-command output, not only agent responses.
- `/export` now reports the path it wrote to; it used to save a file and say nothing.
- `/history` on an empty conversation, and `/mcp reconnect|login|logout`, now say what happened.
- `meka tools list` used fixed column widths, so a long MCP tool name ran the columns together.
- Deferred tool summaries were cut at the first sentence, hiding parameters documented later.
- `[Tool discovery]` claimed deferred tools were "not yet callable" when calling one works.

## [0.38.0] - 2026-08-11

### Added

- Agent memory: durable Markdown notes in `~/.config/meka/memory/`, surviving compaction.
- `memory_write` / `memory_read` / `memory_search` / `memory_delete` tools, all at read permission.
- `meka memory` subcommands and `/memory [name]` to list, inspect, and curate saved memories.
- `[memory] enabled` config (default true) to drop the memory tools and index entirely.
- `[skills] enabled` config (default true) to drop the `skill` tool and skills index entirely.
- Scheduled wakeups: the agent can schedule its own future turns with `schedule_create`.
- `schedule_list` / `schedule_cancel` tools, `meka schedule list|cancel`, and `/schedule`.
- Job gates: a shell command decides whether a due job spends a model turn, so polling is cheap.
- `[schedule]` config for the poll interval, missed-job grace, gate timeout, and per-session cap.
- Scheduled jobs fire under `meka serve`, the REPL, and ACP; `serve` is the durable host.
- Instructions live in `instructions.md`, or split across `instructions/*.md`, in the config dir.
- `MEKA_INSTRUCTIONS_FILE` reads instructions from a path, for mounted ConfigMaps and secrets.
- `meka instructions show` / `path` report the resolved text and where it came from.
- `/rewind [N]` and `meka session rewind` drop recent turns, so a stuck session is recoverable.
- `[[mcp.servers]].required` and `meka mcp add --required` gate a turn on one server, not all.
- `meka session delete --older-than-days <DAYS>` prunes old sessions on demand.

### Changed

- **Breaking:** an unparseable `config.toml` is a startup error, not a silent fallback to defaults.
- **Breaking:** `[prompt].instructions` is gone; move the text to `instructions.md` to start.
- **Breaking:** `[mcp] strict` defaults to false; a server gates a turn only if `required = true`.
- **Breaking:** `[session] retention_days` has no default; unset now keeps every session forever.
- `--instructions` and `MEKA_INSTRUCTIONS` are unaffected; only the config-file key moved.
- `[session] retention_days = 0` is now rejected; it would have deleted everything each startup.
- A configured retention sweep now reports deletions at `warn` instead of `info`.
- `GET /v1/health/ready` ignores failed *optional* MCP servers; only `required` ones mean 503.
- reedline moved from a personal fork to upstream `main`.

### Removed

- **Breaking:** `[session] max_storage_bytes` is gone; delete the key or meka won't start.
- **Breaking:** `${MEKA_SKILL_DIR}` / `${MEKA_SESSION_ID}` in skills; use relative paths instead.

### Fixed

- One provider-rejected message killed a session for good; meka now drops the content and retries.
- The model is told what the provider refused, so it can adapt instead of losing the turn.
- Images were labeled from the filename, `Content-Type`, or MCP `mime_type` instead of the bytes.
- A session already holding a mislabeled image is repaired on resume, with no provider call.
- MCP images above the size providers accept were forwarded anyway, only to be rejected.
- OpenAI-compatible streaming dropped a tool call or text that shared a chunk with `finish_reason`.
- REPL text streamed before an interrupt or error no longer leaks into the next turn's output.
- Calling a tool from an unconnected MCP server said "Unknown tool" instead of naming the cause.
- An unreachable MCP server logged its failure on every background retry, forever; now once.
- `meka provider add <existing>` could overwrite a profile when `config.toml` failed to parse.
- `meka provider remove` truncated `config.toml` to nothing when the file couldn't be read.
- An absurdly large `retention_days` panicked the retention sweep instead of keeping everything.
- The skills and memory indexes no longer render when the tool that opens them is disabled.

## [0.37.0] - 2026-08-10

### Added

- `POST /v1/sessions/{id}/turn` accepts inline `images`, so a remote client can send a picture.
- `GET /v1/info` reports `vision` so clients can check before attaching an image.
- `GET /v1/sessions/{id}` reports `turn_in_flight` so a reconnecting client needn't guess.
- `POST /v1/sessions` accepts `supports_permission_prompts`; false denies gated tools at once.
- MCP `tools/call` now carries `meka/sessionId` in `_meta` so servers can scope session state.
- ACP multi-root workspaces: extra folders are searched and named, not silently dropped.
- Fork a session into an independent copy from the CLI, REPL, HTTP, or ACP.
- ACP clients now see `execute_command` output as it is produced, not only when the command exits.
- Editors that render agent-owned terminals now show shell output live, in a real terminal.

### Changed

- `termimad` render mode is now colored from the same theme as `syntect` instead of grayscale.
- `termimad` no longer centers a top-level heading, which read as a formatting glitch.
- Tools, skills, and MCP instructions moved from the system prompt into the per-turn context.
- **Breaking:** `-c` takes no session id; use `-r`/`--resume <SESSION>` to resume a specific one.
- **Breaking:** `execute_command` no longer runs in the ACP client's terminal; meka always owns it.

### Fixed

- `--oneshot` now honors `-c`/`-r` instead of silently starting a new session.
- Loading a deferred tool no longer reorders the tools array, which invalidated the prompt cache.
- A new skill or a reconnecting MCP server no longer re-caches the whole conversation.
- ACP clients now see images a tool looked at, instead of an `[image]` placeholder.
- `meka session import` no longer leaves a restored session for retention GC to delete.
- Session export/import no longer drops a session's additional workspace roots.
- Re-attaching a session over HTTP now drops orphaned tool calls that broke its next turn.
- An MCP server that fails its initial connect is now retried in the background until it comes up.
- MCP `tools/call` now actually sends `meka/toolUseId`; it was never populated at the call site.
- A command printing a non-UTF-8 byte had its whole output dropped; it is now decoded lossily.
- `syntect` and `raw` dropped a reply's trailing table or unclosed code fence rather than show it.
- `termimad` mode parses real CommonMark: `-`/`+` bullets, `__bold__`, `_italic_`, and links.
- `termimad` mode reflows multi-line paragraphs to the terminal width instead of per line.
- `termimad` mode no longer splits a fenced code block that contains a blank line.
- A `#` or `|` line inside a fenced code block no longer gets blank lines inserted into it.

### Security

- ACP `ask` mode delegated shell commands to the client's terminal, bypassing meka's sandbox.

## [0.36.0] - 2026-08-01

### Added

- ACP clients now see a sub-agent's tool calls stream into its `spawn_agent` tool call.
- MCP servers can now prompt for input in an ACP editor; these were previously always declined.
- `session/prompt` responses now carry session-cumulative token usage.

### Changed

- Upgrade `agent-client-protocol` to 2.0, matching the major version Zed uses.
- `search_contents` now stops searching once the inline match cap is exceeded.

### Fixed

- `find_files` and `search_contents` now stop after 60 seconds instead of running unbounded.
- Both search tools now honor Ctrl+C and ACP `session/cancel`.
- A search that was cut short now says so instead of reporting "no matches".
- Searching no longer logs one warning per unreadable path.
- meka can now read and edit files outside the project an ACP editor has open.
- An ACP write that bypassed the editor now says so in the tool result.

## [0.35.0] - 2026-07-24

### Added

- Claude Opus 5 and Sonnet 5 to the model catalog.

### Changed

- Default new Claude provider profiles to `claude-opus-5`.
- Never send reasoning effort to a Claude Haiku model; the tier has no effort knob.

### Fixed

- Don't send `temperature` to Opus 5, Sonnet 5, or any unrecognized model.
- Default Claude Mythos Preview to `high` effort; it supports `max` but not `xhigh`.

## [0.34.0] - 2026-07-22

### Added

- `claude-api` now supports the `output_config.effort` knob.
- Detect a model's context window from the provider API when unknown, cached in the DB.
- `/status` now shows the resolved model, provider, reasoning effort, and thinking state.

### Changed

- **Breaking:** Reject unknown keys in config files instead of silently ignoring them.
- Unify the effort knob into one `effort` config key for all providers.
- Reasoning effort now defaults per model: `xhigh` where supported, else `high`.
- An explicit effort override is absolute: sent verbatim, no validation or clamping.
- `openai-codex` reads its models catalog for the effort default, not a name guess.
- Match Claude Code 2.1.217 request fidelity.

### Removed

- **Breaking:** Remove the `reasoning_effort` config key; use `effort` instead.

### Fixed

- Recognize Claude Opus 4.5 as effort-capable; it was wrongly omitting effort.
- Don't send reasoning effort to OpenAI models that don't support it, including local models.
- Infer real context windows for gpt-5 models, not 128k.
- Infer 1M context for Claude Opus 4.6+/Sonnet 4.6/Fable 5; Haiku and older stay 200k.

## [0.33.1] - 2026-07-15

### Fixed

- Auto-compaction on openai-codex no longer fails; `complete` now aggregates its own SSE stream.

## [0.33.0] - 2026-07-15

### Added

- Codex login accepts a pasted callback URL when the loopback callback can't be reached.
- Recursive sub-agents, bounded by `session.subagent_max_depth` (default 3) and `max_depth`.
- `spawn_agent` gains a `permission` param to restrict a sub-agent below the parent's level.

### Changed

- Default OpenAI model for new provider profiles is now `gpt-5.6-sol`.

### Fixed

- Report Codex tool-call turns as `tool_use`, not `end_turn`, so they no longer warn.
- Retry a transient mid-stream transport error before any output, instead of failing the turn.
- Add a Codex SSE idle timeout so a hung stream fails fast and retries instead of blocking.

## [0.32.1] - 2026-07-06

### Fixed

- Parse Claude's `extra_usage` credit fields as floats.

## [0.32.0] - 2026-07-04

### Added

- Syntax-highlight fenced code blocks by their language in the terminal renderer (syntect mode).

### Changed

- **Breaking:** Rename the `bat` render mode to `syntect`, after the actual highlighter.
- Upgrade `rmcp` to 2.1 and `agent-client-protocol` to 1.0.

### Removed

- **Breaking:** Remove the MCP sampling, roots, and logging handlers and the `sampling` config/CLI.

## [0.31.0] - 2026-07-02

### Added

- `meka session export --format json` writes a structured, round-trippable export with sub-agents.
- `meka session import <file>` recreates a session tree from a JSON export under fresh IDs.

### Fixed

- Persist user input images instead of dropping them at save time, so they survive resume/export.

## [0.30.0] - 2026-07-02

### Added

- `/usage` command shows account rate-limit windows for `claude-oauth` and `openai-codex`.
- `meka account usage` / `whoami` / `stats` CLI with `--format plain|json` for scripting.
- Retry transient provider errors (429/5xx incl. 529) with bounded backoff, honoring `Retry-After`.

### Fixed

- Handle Claude's mid-stream `event: error` instead of silently dropping it.

## [0.29.4] - 2026-06-30

### Changed

- Resolve relative links in fetched pages to absolute URLs against the page's final URL.

### Fixed

- Preserve `<nav>` and `<footer>` links when fetching a page; both were dropped as boilerplate.

## [0.29.3] - 2026-06-29

### Fixed

- Capture a stdio MCP server's stderr into tracing instead of letting it corrupt the REPL display.

## [0.29.2] - 2026-06-26

### Changed

- Compaction keeps a token-budgeted recent tail and uses a richer, security-aware summary prompt.
- Compact proactively when the next request would overflow the context window, not only reactively.

### Fixed

- Recover from a provider context-window overflow by compacting once and retrying, not failing.

## [0.29.1] - 2026-06-25

### Added

- Report context usage to ACP clients via the standard `usage_update` notification.
- Expose `/status` and `/mcp` as ACP slash commands alongside skills.

## [0.29.0] - 2026-06-23

### Added

- Log a warning for unrecognized provider stop reasons (e.g. `pause_turn`) for diagnosability.

### Changed

- Match newest Claude Code request fidelity.

### Fixed

- Recover thinking-only model turns with a one-shot nudge instead of ending the turn with no text.

## [0.28.0] - 2026-06-17

### Added

- REPL now Tab-completes slash-command names and highlights the command token.
- REPL Tab-completes slash-command arguments: permission levels, skills, MCP servers, /cd paths.
- `meka history list` / `meka history clear` view and clear REPL input history.
- `recall` / `recall_read` tools search and read the full conversation, including compacted turns.

### Changed

- Session subcommands `list`, `export`, and `delete` moved under `meka session` for consistency.
- `meka session export` now exports the full conversation, including turns hidden by compaction.

## [0.27.3] - 2026-06-11

### Changed

- Detect adaptive thinking / effort by excluding known pre-4.6 models, not gating on `>= 4.6`.

### Fixed

- Execute tool calls present in the assistant message regardless of the reported stop reason.
- Show a stand-in message when the model refuses with empty content, instead of a blank turn.

## [0.27.2] - 2026-06-01

### Added

- ACP editor integration gained plans, embedded resource/image input, titles, and tool-call detail.
- `[providers.<name>]` gains `context_window`, `vision`, and `max_output_tokens` overrides.

### Fixed

- Gate adaptive thinking / effort on the parsed Claude model version (`>= 4.6`), not an allowlist.
- REPL log warnings now appear during a turn instead of being buffered until the next prompt.
- Interrupting a turn now persists the partial assistant text so it survives resume.
- `meka acp` exits on client disconnect (stdin EOF) or SIGTERM/Ctrl-C, releasing its session lock.

## [0.27.1] - 2026-05-29

### Fixed

- `!` shell escape and `scratchpad_load_file` / `save_file` honor `/cd`, not the process cwd.

## [0.27.0] - 2026-05-29

### Added

- `meka acp` subcommand for editors that speak the Agent Client Protocol.
- `meka serve` subcommand exposes the agent over HTTP+JSON.
- `meka provider` suite (add/list/use/login/remove) to configure and switch named profiles.
- REPL input history persists across runs in the SQLite DB.
- `MEKA_SANDBOX_BACKEND` overrides `[shell].sandbox_backend`; mekabox uses it to pin Landlock.
- `--sandbox-backend` flag, so the backend is settable via config, env, and CLI consistently.
- `MEKA_RENDER_MODE` overrides `[display].render_mode` for CI / non-TTY runs.
- `/status` shows live context-window usage (tokens / window, percent used, tokens left).
- Cumulative `/status` stats now persist per session and continue across resume.
- `display.show_context_in_prompt` shows a live context gauge in the REPL prompt (opt-in).

### Changed

- Renamed the project `agsh` → `meka`: binary, `~/.config/meka` config dir, `MEKA_*` env vars.
- Renamed the database `sessions.db` → `meka.db`; it now holds more than sessions.
- Providers are now named `[providers.<name>]` profiles with secrets stored in the DB, not config.
- `serde_yaml` (unmaintained) replaced with the maintained `serde_norway` fork.
- `edit_file` now rejects an ambiguous `old_string` (multiple matches without `replace_all`).
- Replaced `todo_write`/`todo_read` with one `todo` tool: `title`, `set` patches, `cancelled`.

### Removed

- `meka setup` wizard and all provider env vars (`MEKA_PROVIDER`, `MEKA_MODEL`, API keys, tokens).
- `[agent] max_turn_requests` cap; it was cutting off legitimate long-running workflows.

### Fixed

- User message persists eagerly so a crash mid-turn no longer loses it.
- OpenAI streaming requests token usage via `stream_options.include_usage`; it reported zero.
- Claude streaming usage merges `message_start` and `message_delta` instead of last-event-wins.
- Auto-compact now measures total context tokens (all tiers + output), correct with Claude caching.

## [0.26.2] - 2026-05-22

### Added

- `spawn_agent` accepts a `skill` parameter to run an installed skill in the sub-agent.

### Changed

- Loaded skill bodies now lead with the skill's base directory so bundled files resolve.

## [0.26.1] - 2026-05-21

### Added

- CI runs `cargo audit` to flag known security advisories in dependencies.

### Changed

- The stream-event channel is bounded and the event log is pruned after compaction, capping memory.
- `grep` traverses directories iteratively, so a deeply-nested tree can't overflow the stack.
- `grep` no longer descends into symlinked directories, removing any symlink-cycle traversal risk.

### Fixed

- Large-output shell commands no longer time out spuriously: the pipes drain before the wait.
- Malformed OpenAI tool-call arguments are rejected explicitly instead of run with empty input.
- `write_file` rejects symlinked targets on Windows, matching the `O_NOFOLLOW` behavior on Unix.
- Landlock sandbox (ABI v6+) now blocks abstract Unix sockets and cross-domain signals.
- Blocking skill-discovery, skill-load, and OS-detection calls no longer stall the async runtime.
- Session-lock guard drop order is now explicit, removing a field-reorder use-after-free hazard.
- Numeric casts on tool inputs (offsets, limits, sizes) are bounds-checked instead of overflowing.
- `todo_write` rejects an unrecognized task status instead of silently mis-rendering it.

## [0.26.0] - 2026-05-20

### Added

- `agsh skill update` re-fetches skills from their `source_url` and replaces them on disk.
- Skill frontmatter gains optional `author` and `source_url` fields.

### Changed

- `skill list`, `mcp list`, `mcp tools` and `list` share one column formatter with dynamic widths.

### Removed

- Skill frontmatter fields `when_to_use`, `allowed_tools`, and `user_invocable`.

### Fixed

- Orphaned session lock files are pruned at startup and after deletions instead of accumulating.

## [0.25.2] - 2026-05-20

### Changed

- Setup wizard no longer prompts for a sandbox backend: it auto-detects at runtime.

### Fixed

- Ctrl+C now interrupts turns started by `/skill` and `/mcp prompt` (and their sub-agents).

## [0.25.1] - 2026-05-19

### Added

- `scratchpad_merge` combines multiple entries into one without routing bytes through context.

### Changed

- `find_files` default cap raised to 500, with a `limit` param; truncation reports the real total.
- `write_file` marks its target as read so `edit_file` no longer needs `force: true` after.
- `read_file`/`find_files`/`search_contents`/`execute_command` descriptions note parallel dispatch.

## [0.25.0] - 2026-05-19

### Added

- `spawn_agent` gains `inherit_scratchpad`: grant the sub-agent read-only access to parent entries.
- `scratchpad_load_file` streams a file into the scratchpad without routing bytes through context.
- `scratchpad_save_file` writes a scratchpad entry to disk without routing bytes through context.
- `scratchpad_rename` renames an entry in place without round-tripping content through the model.

### Changed

- Sub-agents now run unbounded; the prior 20-round cap is removed, no replacement knob.
- `scratchpad_list` renders own and inherited entries in one table with an `Origin` column.
- Scratchpad tool output reports sizes in bytes (was mislabeled "characters": always byte counts).

### Fixed

- Sub-agent writes to inherited scratchpad names error instead of silently shadowing the parent.

## [0.24.1] - 2026-05-19

### Fixed

- Schema upgrade from a 0.23.x DB no longer fails with `no such column: parent_session_id`.

## [0.24.0] - 2026-05-19

### Added

- Sub-agent sessions persist as DB children for auditing; `agsh list --include-children` to view.
- Sub-agents get `load_tool`, `render_image` and every scratchpad tool, scoped to their session.
- `RenderMode::Silent` suppresses all agent output; used by sub-agents.

### Changed

- Sub-agents inherit the parent's MCP tools.
- Sub-agents now run on `Agent::run_turn`; bespoke loop removed.
- Sub-agent token usage now rolls into the parent's `/status` totals.
- Added `idx_sessions_updated_at` so `list`, `resume`, and prune skip the temp sort.
- Session deletion / pruning / storage-limit eviction now rely on `ON DELETE CASCADE`.

### Removed

- Unused `sessions.metadata` column.

### Fixed

- Enable `PRAGMA foreign_keys = ON` so `messages` / `tool_outputs` FK clauses are enforced.

## [0.23.1] - 2026-05-17

### Changed

- Skills cached at startup with mtime-based auto-reload; parse warnings now fire at startup.

### Fixed

- `/skill <name>` error paths no longer hang the REPL when the skill is missing or non-invocable.

## [0.23.0] - 2026-05-17

### Added

- `[shell].sandbox_backend` picks `"landlock"` or `"bubblewrap"` for Linux read-mode sandboxing.
- Setup wizard prompts for the Linux sandbox backend when both options are available.
- `todo_read` tool lets the model fetch the current task list on demand.
- Tool calls in one assistant message dispatch in parallel, `spawn_agent` calls included.

### Changed

- Linux read-mode sandboxing uses Bubblewrap when installed; pin `sandbox_backend` to opt out.
- `execute_command` in read mode hard-errors when the configured sandbox backend is unavailable.
- Sub-agents inherit the parent's permission level instead of being capped at read.
- Each sub-agent has a private todo list, and its `todo_write` no longer renders to the user.
- macOS read-mode sandbox profile hardened: IPC mutation now blocked alongside filesystem writes.

### Fixed

- Windows command timeout now kills the full process tree via a Job Object.
- Session database path no longer defaults to Linux's on macOS or Windows; set `AGSH_DATA_DIR`.

### Security

- `sandbox-exec` invoked via absolute path `/usr/bin/sandbox-exec` instead of `$PATH` lookup.
- Read-mode shell now scrubs the child environment on Linux and macOS (Windows already did).

## [0.22.1] - 2026-05-12

### Added

- `--eager-load-tool SERVER:TOOL` adds session-only entries to a server's `eager_load_tools` list.

### Changed

- CLI `-h` output tightened to fit 80 columns across every subcommand.

## [0.22.0] - 2026-05-11

### Added

- `edit_file` gains `insert_before` and `insert_after` for inserts that rewrite no context.
- `read_file` gained a `regex` parameter mirroring `scratchpad_read`'s line-grep mode.
- Per-server `eager_load_tools` puts named MCP tools in the cacheable prefix, skipping `load_tool`.
- `/history [N]` and `[display].resume_show_recent` reprint past turns in REPL style.

### Changed

- `edit_file` success responses now include a ±3-line snippet around the first edited site.
- `scratchpad_read`, `_edit`, `_list` and `_delete` ship active, with no `load_tool` round trip.

## [0.21.1] - 2026-05-10

### Changed

- Reqwest error messages now expose the full source chain (timeout, reset, TLS, etc.).

## [0.21.0] - 2026-05-10

### Added

- `agsh -c <prefix>` resumes a session by UUID prefix; ambiguous prefixes list matches.
- `openai-codex` provider sends tool-result images as `input_image` blocks (Responses API).

### Fixed

- Images over 2000 px on either axis are downscaled for Claude, per Anthropic's multi-image cap.

## [0.20.0] - 2026-05-09

### Added

- `/status` slash command shows turns, tokens, cache hit ratio, redactions, and message count.
- `[display].show_token_usage` toggles a per-turn `[in / cache hit % / out]` line on stderr.
- `TokenUsage` carries Anthropic's `cache_creation_input_tokens` and `cache_read_input_tokens`.

### Changed

- Image redaction drops to a ~24 MiB watermark, not the minimum, amortizing cache invalidation.
- Image redaction prints a stderr advisory when it fires; it was invisible at default verbosity.

### Fixed

- Claude requests reactively redact oldest tool-result images when body exceeds 30 MiB.

## [0.19.0] - 2026-05-07

### Added

- `--skill <NAME>` invokes a user-invocable skill as the first turn; `[PROMPT]` is prepended.
- `--oneshot` flag exits after the first turn finishes; requires `[PROMPT]` or `--skill`.

### Changed

- Bare `[PROMPT]` / `--skill` now drop into the REPL after the first turn.
- Tool indicators, thinking, todos, spacing newlines, setup prompts, OAuth URLs output to stderr.

### Fixed

- OAuth refresh re-reads the latest stored token, fixing `invalid_grant` between concurrent runs.

## [0.18.4] - 2026-05-04

### Added

- `--instructions` / `AGSH_INSTRUCTIONS` overrides `[prompt].instructions` for one run.
- `agbox` sets `AGSH_INSTRUCTIONS` so the agent knows it can install packages freely.

## [0.18.3] - 2026-05-02

### Fixed

- Skill discovery skips dot-prefixed entries such as `.git` and `.DS_Store` instead of warning.

## [0.18.2] - 2026-05-01

### Changed

- OAuth callback `code`/`state`/`error` parameters are decoded with strict UTF-8, not lossy.
- Session DB pre-touched at 0600 and data/lock/config dirs born at 0700 to close umask windows.

### Fixed

- `search_contents` rejects invalid glob patterns instead of silently scanning the whole tree.
- `set_permissions` failures on the config directory now log a warning instead of being discarded.
- `.expect()` panics on tool registration and compaction-boundary lookup replaced with `?`.
- New `AgshError::Internal` variant for logic-invariant failures that previously panicked.
- MCP tool annotation/meta serialization failures now warn-log instead of being silently dropped.
- `libc::kill` failures during process-group teardown now logged at `debug!`.

### Security

- `canonicalize_for_tool` now errors on resolution failure; `write_file` canonicalizes the parent.
- JWT signing-key permissions now checked on the open `File` to close the stat-then-read TOCTOU.

## [0.18.1] - 2026-04-30

### Added

- `[permissions]` config: pick enabled modes and start mode; `ask` is now opt-in by default.

## [0.18.0] - 2026-04-29

### Added

- `agsh skill list | get | show | add | remove` CLI subcommands for managing user skills.
- `/skill` lists skills; `/skill <name> [extra...]` invokes one, the extra text as a directive.
- `--edit` flag on `agsh skill add` opens the new `SKILL.md` in `$EDITOR` after scaffolding.
- `--from-file` on `agsh skill add` copies an existing template instead of scaffolding from flags.

### Changed

- `/skill <name>` rejects skills marked `user_invocable: false` (gate now consumed).
- `/help` now lists `/skill` and `/mcp` slash commands (previously omitted).
- `scratchpad_read` description and `<large-output>` preview advertise no hard cap on `limit`.

## [0.17.2] - 2026-04-28

### Fixed

- Pinned reedline to a fork containing the fix for upstream `nushell/reedline` issue #1005.
- Long log lines through `ExternalPrinter` no longer cause an apparent screen clear on REPL start.

## [0.17.1] - 2026-04-28

### Fixed

- Startup log lines no longer get clobbered by reedline's prompt redraw.
- `tracing` output flows through reedline's `ExternalPrinter` and prints above the live prompt.

## [0.17.0] - 2026-04-28

### Added

- `load_tool` meta-tool: exposes a deferred tool's schema for use on the next turn.
- `## Tool Discovery` system-prompt section: deferred tools grouped by source.
- `Conversation` newtype wraps the message log; only `append` plus three named methods mutate it.
- Event-sourced conversation persistence: `Vec<Event>` (`Append` + `CompactBoundary`).
- `CompactBoundary::loaded_tools_snapshot` carries the active deferred-tool set across compaction.

### Changed

- Deferred tools are activated by `load_tool` calls in the conversation (no in-memory state).
- System prompt is byte-stable across deferred-tool activation (cache breakpoint 2 stays warm).
- Resumed sessions reconstruct the active tool set from the conversation: no out-of-band state.
- REPL `agsh mcp tools` STATUS column renamed to VISIBILITY.
- `compact_session` appends a `compact_boundary` row instead of DELETEing: log stays append-only.
- All conversation persistence flows through `save_event` / `load_events`.
- Terminology unified: `Conversation` (type), `Event` (storage atom), `Message` (API atom).

### Removed

- `ToolRegistry::activate()` and dispatch-side auto-promotion of deferred tools.
- `SessionManager::clear_messages_only`: no caller after the event-log refactor.
- `pub` visibility on `save_message` / `load_messages` / `StoredMessage`: internal helpers now.

## [0.16.1] - 2026-04-26

### Fixed

- `Continuing session: ...` notice now respects `[display].newline_after_prompt`.

## [0.16.0] - 2026-04-25

### Added

- `openai-codex` provider: ChatGPT subscription auth via OpenAI Responses API.
- `OPENAI_CODEX_TOKEN` env var and `CODEX_CLIENT_ID` override for the Codex login flow.
- `agsh setup` wizard now offers a "ChatGPT subscription login" option.
- `[provider].effort` (claude-oauth): `output_config.effort` low/medium/high. Default high.
- `[provider].redact_thinking` (claude-oauth): send `redact-thinking-2026-02-12`. Default false.
- `[provider].device_id` (claude-oauth): override the persistent `metadata.user_id` device ID.

### Changed

- MCP tool namespace is now `mcp__<server>__<tool>`; matches Claude Code.
- Renamed provider `openai` → `openai-api` (room for a future Codex provider).
- Split provider `claude` into `claude-api` (API key) and `claude-oauth` (Claude Code OAuth).
- OAuth refresh tokens are preserved across the `claude` → `claude-oauth` rename.
- `claude-api` reads `CLAUDE_API_KEY` (no longer reads `ANTHROPIC_API_KEY`).
- `claude-oauth` matches recent Claude Code: betas, context, fingerprint, cache and effort.
- `device_id` is generated/persisted only when the active provider is `claude-oauth`.
- `device_id` seeds from `~/.claude.json`'s `userID` when unset before generating a random one.
- `AuthCredential::OAuthToken` gains optional `account_id` for `openai-codex`'s account header.
- `oauth_tokens` table gains an `account_id` column; existing rows migrate with `NULL`.
- `openai-codex` reqwest client enables cookie jar so chatgpt.com bot-clearance cookies persist.
- `src/mcp.rs` (4754 lines) split into `mcp::{auth, transport, connector, handler}` submodules.
- `src/provider/claude/oauth.rs` (3286 lines) split into `oauth::attestation` + `claude::shared`.
- `src/config.rs` device_id / effort / credential helpers grouped into private inline submodules.
- `create_provider` replaced by `ProviderBuilder` (13 positional params → per-field setters).
- `claude-oauth` error-path body reads log at `warn!` on IO failure instead of silent fallback.
- MCP progress/elicitation sends log at `debug!` when the REPL receiver has been dropped.

### Fixed

- Missing `provider.name` errors with "no provider configured" before credential resolution.
- Unsupported `provider.name` errors with the list of valid providers.

## [0.15.1] - 2026-04-22

### Changed

- Tool-call indicators show the first required arg for MCP tools, not just built-ins.

## [0.15.0] - 2026-04-22

### Added

- `[display].input_style = "reverse"` uses ANSI reverse video (swaps terminal fg/bg).
- `[mcp].strict`, `grace_seconds`, `connect_timeout_seconds` tune the per-turn readiness gate.
- `[[mcp.servers]].disabled` skips a server at startup without removing it from config.
- `agsh mcp disable <name>` / `agsh mcp enable <name>` toggle the disabled flag in config.toml.
- `agsh mcp add --disabled` stages a server without connecting to it on the next start.
- `web_search` detects DuckDuckGo CAPTCHA pages and returns a clear error instead of silent empty.
- `[web]` gains reqwest knobs: request/connect/read timeouts, max redirects, proxy, CA bundle, TLS.

### Changed

- MCP servers connect in parallel in the background; REPL opens immediately, not after Σ(connect).
- Default strict gate: turns abort when any enabled MCP server isn't connected.
- `/mcp list` in the REPL shows live state (connected / pending / failed / disabled) per server.
- `web_search` output: normalized whitespace, source-domain line, bold markdown on matched terms.

### Removed

- `web_search` Google and Bing engines (both consistently bot-blocked).

## [0.14.0] - 2026-04-20

### Added

- `[tools]` gains `allowed_tools`, `disabled_tools` and `tool_permissions` for built-in tools.
- `agsh tools list` prints every built-in tool with its effective permission and enabled state.
- `[display].input_style` styles REPL input so submitted prompts stand out in scrollback.

## [0.13.1] - 2026-04-20

### Changed

- `agsh mcp tools --help` description trimmed to a single line.
- Renamed `src/shell.rs` to `src/repl.rs` and `src/mcp/env.rs` to `src/mcp/expand.rs`.

## [0.13.0] - 2026-04-19

### Added

- `AGSH_CONFIG_DIR` env var overrides the default config directory on every platform.
- System prompt now lists every registered tool with its required permission level inline.
- Per-turn user message carries a `[Permission context]` block naming the current level.
- MCP permission chain: `tool_permissions` > `permission` > `readOnlyHint` > `default_permission`.
- `[mcp] default_permission` config key: global fallback when no server/tool/hint applies.
- `[[mcp.servers]]` supports `allowed_tools` / `disabled_tools` / `tool_permissions` overrides.
- `agsh mcp add` gains repeatable `--allow-tool`, `--disable-tool` and `--tool-permission`.
- `agsh mcp get <name>` now lists allow/block lists and per-tool permission overrides.
- A stale entry in `allowed_tools`, `disabled_tools` or `tool_permissions` warns at connect time.
- `agsh mcp tools <name>` lists every advertised tool, its permission, and which step decided it.
- `agsh mcp` CLI: `list`, `get`, `add`, `remove`, `reconnect`, `login`, `logout` subcommands.
- `agsh mcp add <name> <url-or-command> [args]` auto-detects transport (URL → http, else stdio).
- `agsh mcp add` flags for env/headers, permission, auth (oauth, client-credentials, -jwt, token).
- `agsh mcp add` probes HTTP servers post-persist (RFC 6750 / RFC 9728): 3 s redirects-off GET.
- `agsh mcp add` auto-runs OAuth on auth-required / `--auth oauth`; `--no-login` skips.
- `agsh mcp add` auto-login failure or Ctrl-C rolls the entry back (config + creds + probe cache).
- `agsh mcp login <name>` assumes OAuth authorization_code for an HTTP server with no `[auth]`.
- OAuth callback races the bound TCP listener against a stdin paste so logins work over SSH.
- `/mcp login <server>` and `/mcp logout <server>` REPL commands mirror the CLI subcommands.
- Server `InitializeResult.instructions` spliced into the system prompt each turn.
- Progress notifications forwarded to the REPL as a live status line under the running tool call.
- Form + URL elicitation: the shell prompts the user and returns typed values to the server.
- Tool annotations / `_meta` / `structuredContent` preserved through to the provider.
- Builtin MCP resource/prompt tools for list/read, subscribe/unsubscribe, and get-prompt flows.
- OAuth token revocation via `agsh mcp logout` (RFC 7009) + 15-min auth-probe cache for 401s.
- Tool-call timeout (`AGSH_MCP_TOOL_TIMEOUT`, default 600s) with best-effort cancellation.
- Exponential-backoff reconnect for HTTP MCP (5 attempts, 1s → 30s); stdio retries once.
- `${VAR}` / `${VAR:-default}` expansion across MCP command, args, env, url, headers, auth_token.
- `headers_helper` config field: per-server script emits dynamic HTTP headers at connect-time.
- Windows stdio: auto-wrap `npx`, `.cmd`, `.bat`, `.ps1` commands in `cmd /c`.
- Unicode + server-name sanitization of MCP strings; `agsh`, `ide`, `mcp_*` names rejected.
- `sampling/createMessage` server-to-client flow, opt-in via `sampling = true` + `sampling_limit`.
- `roots/list` advertises the agsh current working directory.
- MCP image tool-result content reaches providers as image blocks instead of `[image content]`.
- OAuth callback listener binds to an ephemeral port when `redirect_port` is omitted.
- Ctrl-C now sends `notifications/cancelled` to the server with the in-flight request id.
- Dynamic tool list refresh on `tools/list_changed`: new tools picked up without restart.

### Changed

- `execute_command` names the platform's shell and warns against wrapping PowerShell twice.
- Per-turn `[Permission context]` is a constant two-line block; no longer enumerates blocked tools.
- The tool catalog lists name and permission for active tools, short summaries for deferred.
- System prompt and `body["tools"]` no longer vary with permission; toggles keep the cache warm.
- **Breaking**: an MCP tool with no `readOnlyHint` and no `[mcp].default_permission` needs `Write`.
- MCP tool-result images capped at 10 MiB and restricted to PNG/JPEG/GIF/WebP; else a placeholder.
- `read_mcp_resource` total output capped at 10 MiB; oversized chunks replaced with a marker.
- `headers_helper` stdout capped at 64 KiB, stderr at 4 KiB, to contain helper misbehavior.
- JWT signing key files rejected on Unix when group/other perm bits are set (must be 0600).
- `agsh mcp add`/`remove` writes config.toml atomically and chmods it 0600 (dir 0700) on Unix.

### Fixed

- `${VAR}` expansion for MCP config preserves multi-byte UTF-8 (previously corrupted non-ASCII).
- MCP tools with an unserializable input schema are skipped with a warning.
- OAuth-authenticated MCP transports now reconnect cleanly mid-session.
- MCP `sampling/createMessage` has a 60 s provider timeout and refunds the sampling slot on error.
- `agsh mcp remove` now clears that server's entries from the resource-update ledger.
- `agsh mcp remove` now also best-effort revokes stored OAuth tokens at the provider (RFC 7009).
- MCP auth-probe cache with `ttl = 0` now correctly treats every entry as stale.
- rmcp's SSE-reconnect warning floored at `error` by default; CDN idle resets no longer spam.
- MCP cancellation notifications now time out after 2 s so a hung transport can't stall Ctrl-C.
- `agsh mcp add` propagates config-read errors instead of silently treating them as an empty file.

### Security

- MCP progress + elicitation strings sanitized before reaching the terminal; no ANSI/RTL spoofing.
- MCP sampling `system_prompt` stripped of Cc/Cf codepoints before reaching the provider.
- `read_mcp_resource` + `get_mcp_prompt` + list tools sanitize server-supplied text and URIs.
- OAuth revocation rejects redirects, caps metadata at 256 KiB, pins endpoint to issuer origin.
- OAuth callback `error=…` query parameter is stripped of Cc/Cf codepoints before display.

## [0.12.0] - 2026-04-18

### Added

- `tests/cli.rs` end-to-end smoke tests for `--version`, `--help`, unknown flags.
- `render::render_error` and `render::render_provider_setup_hint` helpers for CLI output.
- Module-level `//!` doc comments across the codebase; CI runs `cargo doc -D warnings`.
- CI test job runs on Linux, macOS, and Windows to cover platform-specific sandbox code.
- Windows `execute_command` sandbox via Low-integrity token with handle-list inheritance filter.
- Windows sandbox falls back to `CreateProcessWithTokenW` when `SE_INCREASE_QUOTA_NAME` is missing.

### Changed

- Session locking uses OS file locks via `fd-lock` so kernel-released locks survive hard kills.
- `SessionManager::lock_session` is now sync and returns a `SessionLock` RAII handle.
- Schema migration drops the legacy `sessions.locked_by` column to unstick old sessions.
- `execute_command` on Windows invokes PowerShell with `-NoProfile -NonInteractive` always.
- `execute_command` children no longer inherit the agent's stdin; they see immediate EOF.
- Session data dir, lock dir, and DB file are created 0700/0700/0600 on Unix regardless of umask.
- LLM-supplied regex patterns are compiled with 1 MiB size/DFA limits to bound compile-time memory.

### Fixed

- `default_database_path` falls back to `$HOME/.local/share` and errors cleanly when unset.
- Stuck sessions from PID-based locking surviving hard kills (resolved via OS file locks).
- Windows sandbox normal-exit drain now times out after 5s instead of hanging on a grandchild.
- Tool calls with unparseable JSON arguments are now rejected instead of silently run with `{}`.

### Security

- File tools use the canonical path with `O_NOFOLLOW` on Unix, closing a symlink-swap TOCTOU.
- `fetch_url` caps response body at 10 MiB to defend against gzip/brotli decompression bombs.
- Windows Low-integrity sandbox scrubs the child environment so provider API keys aren't inherited.
- On Unix, `execute_command` kills the process group on timeout so no grandchild outlives it.
- Tool indicators strip ANSI CSI escapes and C0 controls, so a command cannot spoof the prompt.
- Permission enforcement now reads the shared permission atomically at the dispatch site.

## [0.11.0] - 2026-04-17

### Added

- `skill` tool for loading named skills.
- YAML frontmatter for skills (description, when_to_use, allowed_tools, version, user_invocable).
- `${AGSH_SKILL_DIR}` and `${AGSH_SESSION_ID}` substitution in skill bodies.
- `[prompt] instructions` config for system-wide instructions injected into every session's prompt.
- `fetch_url` returns a multimodal Image block for image URLs (sandboxed mode, no disk I/O).
- `fetch_url` and `read_file` convert TIFF, ICO, HDR, EXR, TGA, PNM, QOI, DDS, Farbfeld to PNG.
- `render_image` tool views in-memory base64 or scratchpad bytes as a multimodal Image block.

### Changed

- Skills are now directory-based (`~/.config/agsh/skills/<name>/SKILL.md`), not flat files.
- System prompt lists skills by description and when_to_use; agent invokes via `skill` tool.
- `find_files` and `search_contents` descriptions recommend narrow searches, broadening gradually.
- Tool output redirected to scratchpad is never truncated; internal caps are lifted.
- Highlight markdown with `syntect` directly instead of `bat`; reprints are roughly 50x faster.
- Embed Monokai Extended theme from bat for visual parity with the old renderer.
- Drop the `Last message:` banner on session resume; the resuming-session line is sufficient.
- Omit environment info (PWD, date, shell, OS) from prompts in `none` permission mode.

### Fixed

- macOS and Windows CI tests isolate with `AGSH_CONFIG_DIR` rather than the real `config.toml`.
- `cargo doc -D warnings` cleared of broken intra-doc links and bare-URL lints.
- Rename `render_image` input `scratchpad` to `from_scratchpad` so it does not clobber the source.
- Remove redundant 30 KB caps on `execute_command` and `spawn_agent`; oversize handled upstream.
- Show primary param in the tool banner for `skill` and `render_image`.

## [0.10.3] - 2026-04-14

### Fixed

- Fix newlines in tool/ask banners breaking single-line display.

## [0.10.2] - 2026-04-14

### Added

- CI workflow for `cargo fmt --check`, `cargo clippy`, and `cargo test`.
- Tests for `validate_tool_use_chains` in session resume.
- `SessionLockGuard` for panic-safe session unlocking.

### Changed

- Replace `let _ =` silent error discards with explicit handling.
- Extract CSS selectors to `LazyLock` statics in web search parsing.
- Deduplicate tool registration via shared `register_core_tools` helper.
- Replace busy-wait polling with blocking `recv()` in REPL event loop.
- Flatten `execute_tool_calls` into smaller helper methods.
- Resolve all clippy warnings (collapsible ifs, ptr_arg, etc.).

### Fixed

- Add `// SAFETY:` comment to `libc::kill` in session locking.

## [0.10.1] - 2026-04-14

### Fixed

- Fix code blocks rendered without newlines in bat mode.
- Fix extra blank lines after trailing code blocks.
- Fix blank lines between code blocks and surrounding content.

## [0.10.0] - 2026-04-14

### Added

- `/export` slash command to export the current session as Markdown.
- Re-print last message when resuming a session with `-c`.
- Adaptive thinking for Claude 4.6+ models.
- `set_thinking_override` on Provider trait for compaction.
- Optional `reasoning_effort` config for OpenAI o-series models.

### Changed

- Combine `-s` and `-c` CLI flags into `-c [SESSION_ID]`.
- Wrap injected context in `<context>` XML tags for structured parsing.
- Thinking enabled by default (was disabled).
- Default thinking budget: 10K → 16K tokens.
- Default max_tokens: 8K → 32K (non-thinking), dynamic (thinking).
- Preserve thinking blocks in conversation history for Claude API.
- Disable thinking during session compaction.
- Updated context window defaults for GPT-4.1 (1M) and o-series (200K).

### Fixed

- Session list preview now shows actual user input instead of "[Environment context]".

## [0.9.4] - 2026-04-14

### Added

- Output spacing state machine replacing ad-hoc separator flags.
- Blank line after tables in buffer via `normalize_spacing`.
- Validation of tool_use/tool_result chains on session resume.
- Warnings for unparseable messages during session loading.

### Fixed

- Fix missing blank line between tool batches and following text.
- Fix double blank line after todo list before text responses.
- Fix table not followed by blank line in bat render mode.
- Fix `normalize_spacing` splitting tables on incomplete streaming rows.
- Orphaned tool_use blocks no longer cause API errors on resume.

## [0.9.3] - 2026-04-13

### Added

- Table pretty-printing (column alignment) in bat render mode.

### Fixed

- Fix table column misalignment with emoji/wide Unicode characters.

## [0.9.2] - 2026-04-13

### Fixed

- Restore blank line after todo list to separate it from following tool calls.

## [0.9.1] - 2026-04-13

### Fixed

- Remove blank lines between consecutive tool call batches.
- Fix double blank line after todo list display.
- Blank line before text only prints when transitioning from tools.

## [0.9.0] - 2026-04-13

### Added

- `bat` render mode as the new default with syntax-highlighted markdown.

### Changed

- Rename `rich` render mode to `termimad` (`rich` kept as alias).
- Ensure blank line after markdown headers in bat/raw modes.
- Ensure proper spacing around tool indicator batches.

## [0.8.1] - 2026-04-13

### Changed

- Compaction now uses a structured summary prompt with 6 sections.
- Compaction preserves scratchpad entries and recent messages.
- Compaction re-injects environment, todos, and scratchpad inventory.
- Images and large text blocks stripped before summarization.

## [0.8.0] - 2026-04-13

### Added

- `replace_all` parameter for `edit_file` tool to replace all occurrences in a file.
- `force` parameter for `edit_file` tool to bypass the read-before-edit requirement.
- Read-before-edit enforcement: `edit_file` requires `read_file` on the same path first.
- `todo_write` tool for structured task tracking within a session.
- Ask permission mode (`a`): prompts user to approve/deny each tool call individually.
- Extended thinking support for the Claude provider (`[thinking]` config section).
- `read_file` returns base64-encoded images for `.png`, `.jpg`, `.gif`, `.webp` and `.bmp`.
- `TokenUsage` tracking parsed from Claude and OpenAI API responses.
- Auto-compact: automatically compacts conversation when input tokens exceed 80% of context window.
- `spawn_agent` tool for delegating research tasks to read-only sub-agents.
- Deferred tool loading: MCP tools listed in system prompt but schemas sent on first use.
- `raw` parameter for `fetch_url` tool to return untreated HTML instead of markdown.
- Scratchpad provides session-scoped, name-keyed agent working memory.
- `scratchpad_write`, `_read`, `_edit`, `_list` and `_delete` tools.
- `scratchpad` parameter on all tools to save output directly.
- Auto-persist for oversized tool results (>30K chars) with `{tool}_{N}` naming.
- Per-tool output caps to prevent context overflow.
- `read_file` defaults to 2000 lines and rejects images over 3.75MB.
- Session export resolves persisted large outputs back to full content.

### Changed

- Permission levels expanded from 3 to 4: none, read, ask, write.
- `ToolResult.content` changed from `String` to `Vec<ToolResultContent>` for multimodal support.
- `Provider::complete()` now returns `TokenUsage` alongside the message and stop reason.
- `edit_file` success message now reports the number of replacements made.
- Tool outputs tied to session lifecycle: deleted with session/messages cleanup.

## [0.7.1] - 2026-04-04

### Changed

- Optimize prompt caching to avoid KV cache invalidation across turns and tool-use loops.

## [0.7.0] - 2026-04-04

### Changed

- Adapted Claude provider to match current claude-code header and attestation requirements.

## [0.6.1] - 2026-03-28

### Fixed

- Fixed build failure with rmcp 1.3.0 by using `OAuthClientConfig` builder API.
- OpenAI provider not parsing top-level `name`/`arguments` in proxy tool call responses.

## [0.6.0] - 2026-03-25

### Added

- Shift+Enter as an alternative to Alt+Enter for inserting newlines in the REPL.
- `headers` parameter for `fetch_url` and `web_search` tools to set custom HTTP headers.
- `regex` parameter for `fetch_url` tool to filter page content by pattern.

### Changed

- Changed default web user agent to Chrome for better content fetching success rates.

## [0.5.3] - 2026-03-18

### Changed

- Reduced `fetch_url` default `max_length` from 50000 to 30000.

### Fixed

- User prompts are no longer recorded in history when the server returns an error.
- The blank line after the agent's response is now printed even when an error occurs.
- Partial assistant responses are now saved to history on Ctrl+C interrupt.

## [0.5.2] - 2026-03-17

### Changed

- `fetch_url` tool accepts optional `max_length` parameter (default: 50000, 0 for no limit).

## [0.5.1] - 2026-03-17

### Changed

- Generate dynamic billing header with content-based hashing for Claude OAuth requests.
- Replaced custom HTML search result parsers with `scraper` crate for CSS selectors.
- Replaced custom `urldecode` with `percent-encoding` crate (already a transitive dep).
- Replaced custom `ceil_char_boundary` utility with stdlib `str::ceil_char_boundary`.
- Reuse a single `reqwest::Client` for web tools instead of constructing one per request.
- Extracted duplicated timestamp calculation in Claude provider into a helper function.

### Fixed

- Claude OAuth requests failing with 400.
- `urldecode` incorrectly handling multi-byte UTF-8 percent-encoded sequences.

## [0.5.0] - 2026-03-16

### Added

- OAuth auth for MCP HTTP servers: client credentials, JWT signing, and PKCE.
- Persistent MCP OAuth credential storage in SQLite with automatic token refresh.

### Changed

- Default render mode changed from `raw` to `rich`.
- Raw render mode now prints output verbatim, only formatting tables with aligned columns.
- Upgraded `reqwest` from 0.12 to 0.13.

### Removed

- Custom raw mode ANSI markdown renderer (replaced with passthrough + table alignment).
- `unicode-width` direct dependency.

### Fixed

- Trailing newlines in agent responses causing duplicate blank lines before the next prompt.

## [0.4.1] - 2026-03-14

### Added

- `display.show_path_in_prompt` config to toggle working directory in the prompt.

## [0.4.0] - 2026-03-14

### Added

- Working directory displayed in the shell prompt with tilde shortening for home dir.
- `/cd` slash command for changing the working directory.
- MCP client support: external tool servers via `[[mcp.servers]]` with stdio and HTTP.
- MCP tools namespaced as `server__tool` with per-server permission configuration.
- `delete` subcommand to delete specific or all sessions.
- `list` subcommand to display past sessions with timestamps and preview text.
- `export` subcommand to export session history as Markdown.
- Raw markdown render mode with ANSI highlighting via `--render-mode raw` or config.
- Table column alignment in raw render mode with Unicode-width-aware CJK padding.
- `Database` error variant for SQLite errors (previously misclassified as `Config`).
- Unit tests for CLI parsing, slash commands, PKCE/OAuth, and rendering (31 tests).
- Unit tests for malformed API response handling (missing `id`, `name`, `message`).

### Changed

- Default render mode changed from `rich` to `raw`.
- Split `display.show_session_id` into `on_create` and `on_exit` variants.
- Replaced all `.expect()` calls in production code with error propagation via `?`.
- Replaced all `let _ =` on fallible operations with proper error logging.
- Removed organizational section divider comments to comply with coding guidelines.
- Deduplicated stop reason parsing into `parse_openai/claude_stop_reason` helpers.
- Deduplicated OpenAI streaming tool call finalization into a helper function.
- Config file writing now uses proper TOML serialization instead of string formatting.
- Replaced `unwrap_or_default()` in message serialization with error propagation.
- Added `tracing::warn!` for fallback JSON parsing of malformed tool arguments.
- Introduced `AgentOptions` struct to reduce `Agent::new` parameter count.
- Resolved all clippy warnings (collapsible if, wildcard patterns, C string literals).
- Renamed single-letter closure variables in provider parsing to descriptive names.
- Replaced `unwrap_or_default()` on tool call fields with proper error propagation.
- Replaced direct JSON indexing with `.get()` and error handling in provider parsing.
- Split `provider.rs` into module: shared types, `claude.rs`, and `openai.rs`.
- Split `tools.rs` into module: registry, `file.rs`, `search.rs`, `shell.rs`, `web.rs`.

### Fixed

- Streaming mode now shows full API error body instead of a generic error message.
- Multi-line paste now inserts all lines into the buffer instead of executing immediately.
- TOML injection in `write_config_file` when API keys contain special characters.
- Pre-existing test compilation errors in `ClaudeProvider::new` and `create_provider`.

## [0.3.1] - 2026-03-12

### Fixed

- OAuth token refresh failing with 400 due to missing `client_id` and form-encoded body.

## [0.3.0] - 2026-03-11

### Added

- First-launch setup wizard for provider, authentication, and model configuration.
- `agsh setup` subcommand to re-run the configuration wizard.
- OAuth Authorization Code flow with PKCE for Claude provider authentication.
- OAuth token auth for Claude via `CLAUDE_OAUTH_TOKEN` env var or config.
- Database-backed OAuth token storage with automatic refresh.
- Configurable OAuth token refresh endpoint via `provider.oauth_token_url`.

### Changed

- Renamed `anthropic` provider to `claude` (breaking: `--provider anthropic` removed).
- Renamed `ANTHROPIC_API_KEY` env var to `CLAUDE_API_KEY`.
- API key no longer required at startup when an OAuth token is stored in the database.

## [0.2.0] - 2026-03-06

### Added

- Slash commands: `/help`, `/exit`, `/clear`, `/session`, `/permission`, `/compact`.
- Skills are user-defined Markdown knowledge files the agent can discover and read.
- Configurable context window limiting via `[session] context_messages`.
- Automatic session cleanup via `[session] retention_days` and `max_storage_bytes`.

### Changed

- One-shot prompt is now a positional argument (`agsh "prompt"`) instead of a flag.
- Switched `reqwest` from `native-tls` to `rustls-tls` for pure-Rust TLS.
- Added release profile optimizations (`lto`, `codegen-units = 1`, `strip`).
- Added Rust dependency caching in CI workflow.
- Removed OpenSSL system dependency installation from CI.

## [0.1.2] - 2026-03-05

### Added

- Windows binary icon embedding via `winres`.

### Fixed

- Panic on multi-byte UTF-8 chars in web search HTML parsers (Google, Bing).

## [0.1.1] - 2026-03-05

### Added

- Read-only filesystem sandboxing for shell commands using Landlock and sandbox-exec.
- Configurable sandbox toggle via `[shell] sandbox` config option.
- Conditional system prompt for read mode based on sandbox availability.

### Fixed

- Panic on multi-byte UTF-8 chars in web search results and URL fetching truncation.

## [0.1.0] - 2026-03-05

### Added

- Interactive REPL shell with natural language input.
- One-shot mode via positional `[PROMPT]` argument.
- OpenAI and Claude LLM provider support with streaming.
- Three-level permission system (none/read/write) with Shift+Tab cycling.
- Built-in tools: `read_file`, `write_file`, `edit_file`, `find_files`, and more.
- Session persistence with SQLite (create, resume with `-s`, continue with `-c`).
- Session locking to prevent concurrent access.
- `!` prefix shell escape for direct command execution.
- `exit`/`quit` keywords and Ctrl+D to leave the shell.
- TOML configuration file with `[provider]`, `[display]`, and `[web]` sections.
- Configurable user agent for web requests via `[web] user_agent`.
- Cross-platform support for Windows (PowerShell) and macOS.
- Platform-specific OS detection in system prompt (Linux, macOS, Windows).
- Leading newline stripping from LLM streaming output.
- mdBook documentation site.
- GitHub Actions workflows for documentation deployment and release builds.
- MIT license.

[Unreleased]: https://github.com/k4yt3x/meka/compare/0.97.0...HEAD
[0.97.0]: https://github.com/k4yt3x/meka/compare/0.96.2...0.97.0
[0.96.2]: https://github.com/k4yt3x/meka/compare/0.96.1...0.96.2
[0.96.1]: https://github.com/k4yt3x/meka/compare/0.96.0...0.96.1
[0.96.0]: https://github.com/k4yt3x/meka/compare/0.95.0...0.96.0
[0.95.0]: https://github.com/k4yt3x/meka/compare/0.94.0...0.95.0
[0.94.0]: https://github.com/k4yt3x/meka/compare/0.93.0...0.94.0
[0.93.0]: https://github.com/k4yt3x/meka/compare/0.92.0...0.93.0
[0.92.0]: https://github.com/k4yt3x/meka/compare/0.91.0...0.92.0
[0.91.0]: https://github.com/k4yt3x/meka/compare/0.90.0...0.91.0
[0.90.0]: https://github.com/k4yt3x/meka/compare/0.89.0...0.90.0
[0.89.0]: https://github.com/k4yt3x/meka/compare/0.88.3...0.89.0
[0.88.3]: https://github.com/k4yt3x/meka/compare/0.88.2...0.88.3
[0.88.2]: https://github.com/k4yt3x/meka/compare/0.88.1...0.88.2
[0.88.1]: https://github.com/k4yt3x/meka/compare/0.88.0...0.88.1
[0.88.0]: https://github.com/k4yt3x/meka/compare/0.87.0...0.88.0
[0.87.0]: https://github.com/k4yt3x/meka/compare/0.86.0...0.87.0
[0.86.0]: https://github.com/k4yt3x/meka/compare/0.85.0...0.86.0
[0.85.0]: https://github.com/k4yt3x/meka/compare/0.84.0...0.85.0
[0.84.0]: https://github.com/k4yt3x/meka/compare/0.83.0...0.84.0
[0.83.0]: https://github.com/k4yt3x/meka/compare/0.82.0...0.83.0
[0.82.0]: https://github.com/k4yt3x/meka/compare/0.81.0...0.82.0
[0.81.0]: https://github.com/k4yt3x/meka/compare/0.80.0...0.81.0
[0.80.0]: https://github.com/k4yt3x/meka/compare/0.79.0...0.80.0
[0.79.0]: https://github.com/k4yt3x/meka/compare/0.78.0...0.79.0
[0.78.0]: https://github.com/k4yt3x/meka/compare/0.77.0...0.78.0
[0.77.0]: https://github.com/k4yt3x/meka/compare/0.76.0...0.77.0
[0.76.0]: https://github.com/k4yt3x/meka/compare/0.75.0...0.76.0
[0.75.0]: https://github.com/k4yt3x/meka/compare/0.74.0...0.75.0
[0.74.0]: https://github.com/k4yt3x/meka/compare/0.73.0...0.74.0
[0.73.0]: https://github.com/k4yt3x/meka/compare/0.72.0...0.73.0
[0.72.0]: https://github.com/k4yt3x/meka/compare/0.71.0...0.72.0
[0.71.0]: https://github.com/k4yt3x/meka/compare/0.70.0...0.71.0
[0.70.0]: https://github.com/k4yt3x/meka/compare/0.69.0...0.70.0
[0.69.0]: https://github.com/k4yt3x/meka/compare/0.68.1...0.69.0
[0.68.1]: https://github.com/k4yt3x/meka/compare/0.68.0...0.68.1
[0.68.0]: https://github.com/k4yt3x/meka/compare/0.67.0...0.68.0
[0.67.0]: https://github.com/k4yt3x/meka/compare/0.66.0...0.67.0
[0.66.0]: https://github.com/k4yt3x/meka/compare/0.65.0...0.66.0
[0.65.0]: https://github.com/k4yt3x/meka/compare/0.64.1...0.65.0
[0.64.1]: https://github.com/k4yt3x/meka/compare/0.64.0...0.64.1
[0.64.0]: https://github.com/k4yt3x/meka/compare/0.63.0...0.64.0
[0.63.0]: https://github.com/k4yt3x/meka/compare/0.62.0...0.63.0
[0.62.0]: https://github.com/k4yt3x/meka/compare/0.61.0...0.62.0
[0.61.0]: https://github.com/k4yt3x/meka/compare/0.60.0...0.61.0
[0.60.0]: https://github.com/k4yt3x/meka/compare/0.59.0...0.60.0
[0.59.0]: https://github.com/k4yt3x/meka/compare/0.58.0...0.59.0
[0.58.0]: https://github.com/k4yt3x/meka/compare/0.57.0...0.58.0
[0.57.0]: https://github.com/k4yt3x/meka/compare/0.56.0...0.57.0
[0.56.0]: https://github.com/k4yt3x/meka/compare/0.55.0...0.56.0
[0.55.0]: https://github.com/k4yt3x/meka/compare/0.54.1...0.55.0
[0.54.1]: https://github.com/k4yt3x/meka/compare/0.54.0...0.54.1
[0.54.0]: https://github.com/k4yt3x/meka/compare/0.53.0...0.54.0
[0.53.0]: https://github.com/k4yt3x/meka/compare/0.52.0...0.53.0
[0.52.0]: https://github.com/k4yt3x/meka/compare/0.51.0...0.52.0
[0.51.0]: https://github.com/k4yt3x/meka/compare/0.50.0...0.51.0
[0.50.0]: https://github.com/k4yt3x/meka/compare/0.49.0...0.50.0
[0.49.0]: https://github.com/k4yt3x/meka/compare/0.48.0...0.49.0
[0.48.0]: https://github.com/k4yt3x/meka/compare/0.47.1...0.48.0
[0.47.1]: https://github.com/k4yt3x/meka/compare/0.47.0...0.47.1
[0.47.0]: https://github.com/k4yt3x/meka/compare/0.46.0...0.47.0
[0.46.0]: https://github.com/k4yt3x/meka/compare/0.45.1...0.46.0
[0.45.1]: https://github.com/k4yt3x/meka/compare/0.45.0...0.45.1
[0.45.0]: https://github.com/k4yt3x/meka/compare/0.44.4...0.45.0
[0.44.4]: https://github.com/k4yt3x/meka/compare/0.44.3...0.44.4
[0.44.3]: https://github.com/k4yt3x/meka/compare/0.44.2...0.44.3
[0.44.2]: https://github.com/k4yt3x/meka/compare/0.44.1...0.44.2
[0.44.1]: https://github.com/k4yt3x/meka/compare/0.44.0...0.44.1
[0.44.0]: https://github.com/k4yt3x/meka/compare/0.43.0...0.44.0
[0.43.0]: https://github.com/k4yt3x/meka/compare/0.42.2...0.43.0
[0.42.2]: https://github.com/k4yt3x/meka/compare/0.42.1...0.42.2
[0.42.1]: https://github.com/k4yt3x/meka/compare/0.42.0...0.42.1
[0.42.0]: https://github.com/k4yt3x/meka/compare/0.41.0...0.42.0
[0.41.0]: https://github.com/k4yt3x/meka/compare/0.40.0...0.41.0
[0.40.0]: https://github.com/k4yt3x/meka/compare/0.39.0...0.40.0
[0.39.0]: https://github.com/k4yt3x/meka/compare/0.38.0...0.39.0
[0.38.0]: https://github.com/k4yt3x/meka/compare/0.37.0...0.38.0
[0.37.0]: https://github.com/k4yt3x/meka/compare/0.36.0...0.37.0
[0.36.0]: https://github.com/k4yt3x/meka/compare/0.35.0...0.36.0
[0.35.0]: https://github.com/k4yt3x/meka/compare/0.34.0...0.35.0
[0.34.0]: https://github.com/k4yt3x/meka/compare/0.33.1...0.34.0
[0.33.1]: https://github.com/k4yt3x/meka/compare/0.33.0...0.33.1
[0.33.0]: https://github.com/k4yt3x/meka/compare/0.32.1...0.33.0
[0.32.1]: https://github.com/k4yt3x/meka/compare/0.32.0...0.32.1
[0.32.0]: https://github.com/k4yt3x/meka/compare/0.31.0...0.32.0
[0.31.0]: https://github.com/k4yt3x/meka/compare/0.30.0...0.31.0
[0.30.0]: https://github.com/k4yt3x/meka/compare/0.29.4...0.30.0
[0.29.4]: https://github.com/k4yt3x/meka/compare/0.29.3...0.29.4
[0.29.3]: https://github.com/k4yt3x/meka/compare/0.29.2...0.29.3
[0.29.2]: https://github.com/k4yt3x/meka/compare/0.29.1...0.29.2
[0.29.1]: https://github.com/k4yt3x/meka/compare/0.29.0...0.29.1
[0.29.0]: https://github.com/k4yt3x/meka/compare/0.28.0...0.29.0
[0.28.0]: https://github.com/k4yt3x/meka/compare/0.27.3...0.28.0
[0.27.3]: https://github.com/k4yt3x/meka/compare/0.27.2...0.27.3
[0.27.2]: https://github.com/k4yt3x/meka/compare/0.27.1...0.27.2
[0.27.1]: https://github.com/k4yt3x/meka/compare/0.27.0...0.27.1
[0.27.0]: https://github.com/k4yt3x/meka/compare/0.26.2...0.27.0
[0.26.2]: https://github.com/k4yt3x/meka/compare/0.26.1...0.26.2
[0.26.1]: https://github.com/k4yt3x/meka/compare/0.26.0...0.26.1
[0.26.0]: https://github.com/k4yt3x/meka/compare/0.25.2...0.26.0
[0.25.2]: https://github.com/k4yt3x/meka/compare/0.25.1...0.25.2
[0.25.1]: https://github.com/k4yt3x/meka/compare/0.25.0...0.25.1
[0.25.0]: https://github.com/k4yt3x/meka/compare/0.24.1...0.25.0
[0.24.1]: https://github.com/k4yt3x/meka/compare/0.24.0...0.24.1
[0.24.0]: https://github.com/k4yt3x/meka/compare/0.23.1...0.24.0
[0.23.1]: https://github.com/k4yt3x/meka/compare/0.23.0...0.23.1
[0.23.0]: https://github.com/k4yt3x/meka/compare/0.22.1...0.23.0
[0.22.1]: https://github.com/k4yt3x/meka/compare/0.22.0...0.22.1
[0.22.0]: https://github.com/k4yt3x/meka/compare/0.21.1...0.22.0
[0.21.1]: https://github.com/k4yt3x/meka/compare/0.21.0...0.21.1
[0.21.0]: https://github.com/k4yt3x/meka/compare/0.20.0...0.21.0
[0.20.0]: https://github.com/k4yt3x/meka/compare/0.19.0...0.20.0
[0.19.0]: https://github.com/k4yt3x/meka/compare/0.18.4...0.19.0
[0.18.4]: https://github.com/k4yt3x/meka/compare/0.18.3...0.18.4
[0.18.3]: https://github.com/k4yt3x/meka/compare/0.18.2...0.18.3
[0.18.2]: https://github.com/k4yt3x/meka/compare/0.18.1...0.18.2
[0.18.1]: https://github.com/k4yt3x/meka/compare/0.18.0...0.18.1
[0.18.0]: https://github.com/k4yt3x/meka/compare/0.17.2...0.18.0
[0.17.2]: https://github.com/k4yt3x/meka/compare/0.17.1...0.17.2
[0.17.1]: https://github.com/k4yt3x/meka/compare/0.17.0...0.17.1
[0.17.0]: https://github.com/k4yt3x/meka/compare/0.16.1...0.17.0
[0.16.1]: https://github.com/k4yt3x/meka/compare/0.16.0...0.16.1
[0.16.0]: https://github.com/k4yt3x/meka/compare/0.15.1...0.16.0
[0.15.1]: https://github.com/k4yt3x/meka/compare/0.15.0...0.15.1
[0.15.0]: https://github.com/k4yt3x/meka/compare/0.14.0...0.15.0
[0.14.0]: https://github.com/k4yt3x/meka/compare/0.13.1...0.14.0
[0.13.1]: https://github.com/k4yt3x/meka/compare/0.13.0...0.13.1
[0.13.0]: https://github.com/k4yt3x/meka/compare/0.12.0...0.13.0
[0.12.0]: https://github.com/k4yt3x/meka/compare/0.11.0...0.12.0
[0.11.0]: https://github.com/k4yt3x/meka/compare/0.10.3...0.11.0
[0.10.3]: https://github.com/k4yt3x/meka/compare/0.10.2...0.10.3
[0.10.2]: https://github.com/k4yt3x/meka/compare/0.10.1...0.10.2
[0.10.1]: https://github.com/k4yt3x/meka/compare/0.10.0...0.10.1
[0.10.0]: https://github.com/k4yt3x/meka/compare/0.9.4...0.10.0
[0.9.4]: https://github.com/k4yt3x/meka/compare/0.9.3...0.9.4
[0.9.3]: https://github.com/k4yt3x/meka/compare/0.9.2...0.9.3
[0.9.2]: https://github.com/k4yt3x/meka/compare/0.9.1...0.9.2
[0.9.1]: https://github.com/k4yt3x/meka/compare/0.9.0...0.9.1
[0.9.0]: https://github.com/k4yt3x/meka/compare/0.8.1...0.9.0
[0.8.1]: https://github.com/k4yt3x/meka/compare/0.8.0...0.8.1
[0.8.0]: https://github.com/k4yt3x/meka/compare/0.7.1...0.8.0
[0.7.1]: https://github.com/k4yt3x/meka/compare/0.7.0...0.7.1
[0.7.0]: https://github.com/k4yt3x/meka/compare/0.6.1...0.7.0
[0.6.1]: https://github.com/k4yt3x/meka/compare/0.6.0...0.6.1
[0.6.0]: https://github.com/k4yt3x/meka/compare/0.5.3...0.6.0
[0.5.3]: https://github.com/k4yt3x/meka/compare/0.5.2...0.5.3
[0.5.2]: https://github.com/k4yt3x/meka/compare/0.5.1...0.5.2
[0.5.1]: https://github.com/k4yt3x/meka/compare/0.5.0...0.5.1
[0.5.0]: https://github.com/k4yt3x/meka/compare/0.4.1...0.5.0
[0.4.1]: https://github.com/k4yt3x/meka/compare/0.4.0...0.4.1
[0.4.0]: https://github.com/k4yt3x/meka/compare/0.3.1...0.4.0
[0.3.1]: https://github.com/k4yt3x/meka/compare/0.3.0...0.3.1
[0.3.0]: https://github.com/k4yt3x/meka/compare/0.2.0...0.3.0
[0.2.0]: https://github.com/k4yt3x/meka/compare/0.1.2...0.2.0
[0.1.2]: https://github.com/k4yt3x/meka/compare/0.1.1...0.1.2
[0.1.1]: https://github.com/k4yt3x/meka/compare/0.1.0...0.1.1
[0.1.0]: https://github.com/k4yt3x/meka/releases/tag/0.1.0
