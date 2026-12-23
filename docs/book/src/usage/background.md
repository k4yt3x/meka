# Background tasks

An ordinary tool call holds the turn open until it returns. That is right for reading a file and wrong for a twenty-minute build: the agent cannot answer anything else while it waits, and the alternative it reaches for on its own, `nohup … &` plus polling, gets no notification when the work is done.

A **background tool call** returns immediately with a task id and delivers its result later while
a resident host is running. A one-shot run waits at exit and prints the outcome without another
model turn, so work needed for its answer should stay in the foreground.

**Off by default.** Turn it on with:

```toml
[background]
enabled = true
max_tasks = 10   # concurrent per session
```

## When to enable it

This changes the contract of the primary interaction. Without it, you ask and the agent answers. With it, you ask, the agent answers, and something else may interrupt you several minutes later.

That is right for an **assistant** that runs unattended, keeps talking while work proceeds, and reports when it lands. It is usually wrong for the interactive case, someone at a terminal using the screen like a command line, where blocking is what you want and asynchrony is a surprise.

Every other capability block (`[schedule]`, `[skills]`, `[memory]`) defaults on. This one does not, because skills and memory add capability without changing when a turn ends, and a schedule, whose fire can keep a turn going past its answer, takes an explicit act to create.

## How the agent uses it

Once enabled, the tools whose call can outlast a round gain an optional `background` parameter:
`shell_execute`, `web_fetch`, `agent_spawn`, `agent_followup`, every tool an MCP server provides,
and the MCP resource and prompt tools that ask the server. The rest never offer it and refuse it:
a call that takes milliseconds gains nothing from detaching, and some tools (the checklist tools,
`tool_load`, `tool_search`) record their effect in the result the call is answered with, which a
background call answers with its start instead. A deferred tool called through
[`tool_call`](../tools/overview.md#deferred-tools) takes `background` inside `arguments`, where
its own call would carry it.

```text
shell_execute({"command": "cargo test --all", "timeout_ms": 900000, "background": true})
```

Background execution does not extend a tool's timeout. The example gives the command fifteen
minutes; without `timeout_ms`, the shell's usual thirty-second timeout still applies.

That returns something like:

```text
Started in the background as task 7f3a1c22 (cargo test --all). Use `task_list` for status. Use `task_cancel` to stop it.
```

What can refuse the call before its work starts does so before it returns: its arguments are
read, the command's confinement is checked, the fetch's request is built and an address written
in its URL checked, and a sub-agent's session is created. A call refused there is answered with
the refusal at once, as it would be in the foreground, and leaves no task. A host name that
resolves to a refused address is found out when the fetch connects, so that refusal comes in the
report. A backgrounded `agent_spawn` or `agent_followup` names the
sub-agent it runs, so the agent can reach it with `agent_steer` while it works:

```text
Started in the background as task 7f3a1c22 (count the files). It runs sub-agent 3e9b51d0-…. Use `agent_steer` to message it. Use `task_list` for status. Use `task_cancel` to stop it.
```

`task_list` shows the sub-agent a task runs, and `agent_list` shows each sub-agent's state, the
task running it and what it was asked.

The agent then carries on. When the task ends between turns, its outcome arrives as a new turn:

```text
[Background task reporting at 2026-08-12 14:31 +02:00]
You started these earlier and did not wait for them. Pick the work back up from here; do not restate this header.

---

**7f3a1c22** (cargo test --all) finished after 12m 4s.

> test result: ok. 1674 passed; 0 failed
```

That is the model's prompt, with what the task printed quoted line by line, so that no line of it
can pass for the report's own header, another task's, or a prompt after it. The screen does not
echo it, any more than it prints a tool's output:
a stage direction above the reply says what reported, `Background task 7f3a1c22 finished after
12m 4s`, and the reply carries the result. Under `meka serve` the message reaches the feed as
`message.appended` with a `background_report` block. An ACP editor is shown a card for each task,
titled with the same direction and holding what the task returned, with the task under
`_meta.background`; the prompt itself is shown to no editor.

When the task ends while a turn is running, the outcome lands inside that turn instead, at its next
round boundary: behind the results of the round that was running, in the same message, or after the
reply that would have ended the turn, which then goes on, the way a message sent to a working agent
does. The header is the same, and the trailer tells the model to carry on rather than to answer.
Nothing cuts a reply for a report: the outcome waits for the reply to end. The screen says the same
stage direction, `meka serve` puts a `task.reported` event on the turn with the text the model read,
and an ACP editor gets the same cards. A resumed session replays the direction where the report
landed, and a session reopened in an editor the cards, since the log records a report as a block of
its own rather than as words.

Running tasks also appear in the per-turn context under `[Background]`, so the agent can see what it already started and does not launch a second copy:

```text
[Background]
Tasks still running.

- **7f3a1c22**: cargo test --all
```

That section is rendered fresh every turn from live state, so it is always current rather than something the agent has to reconstruct. It carries **no results**: an outcome is permanent and belongs in the conversation, delivered as its own turn. The section disappears entirely when nothing is running.

## Outcomes

Every task ends in one of four states, and every one of them is reported: inside a running turn, as a turn of its own otherwise, and printed by `--oneshot` when its one turn did not carry it:

| Status | Meaning |
|--------|---------|
| `completed` | The tool returned successfully |
| `failed` | The tool returned an error |
| `canceled` | Stopped on request, via `task_cancel`, `/task cancel`, or a second Ctrl+C |
| `interrupted` | The session holding it went away: Meka exited or was signaled, or the client closed the session |

`interrupted` is the one that matters most. A task in flight when Meka lets go of its session cannot be resumed, so it is stopped and recorded as interrupted on the way out, and reported the next time something takes ownership of that session: a screen resume, a `meka serve` reattach, or an ACP `session/load`. A process that dies writes nothing; the *next* owner does the retiring then, because holding the session lock is what proves the previous owner is gone. Without this the agent would wait forever on a result it had usually already promised someone.

Large output is written to a [scratchpad](../tools/scratchpad.md) entry and the delivered turn carries the beginning plus the entry name, so a long build log does not occupy the conversation permanently. A call that names a `scratchpad` entry has its whole output saved there instead, whatever its size, and the delivered turn says where it went rather than carrying it; a task stopped before its work came back writes nothing there. A report carries text alone, so an image the tool returned (an MCP screenshot, a fetched picture) is saved to a scratchpad entry of its own, which `image_render` shows, and the report names the entry where the image was.

## Managing tasks

The agent has `task_list` and `task_cancel`. You have:

```bash
/task                    # list this session's tasks
/task show 7f3a1c22      # one task in full, including its whole id
/task cancel 7f3a1c22    # stop one
/task cancel --all       # stop all of them
```

A canceled task still reports back, so the agent learns it stopped rather than waiting on it, but
it does not interrupt to say so. Every other outcome wakes the agent when it lands, because nobody
chose it: a build finished, a tool failed, or a host died holding the task. A cancellation is always
somebody's deliberate act, and that somebody already knows, so it waits and is read at the next
round boundary of a running turn, or at the top of whichever turn the session takes next (yours, or
one a schedule's fire opened), as part of that message rather than as one of its own. Canceling several tasks
costs no turns at all.

A task reports to the session it started in, so the screen's `/resume` and `/fork` are refused
while one of the session's tasks still runs: stop them with `/task cancel --all`, or wait for them
to end.

On the screen, `/task` is a picker of the session's tasks. Words that are none of these shapes
(`/task cancel` alone, `/task show a b`) list too, since they name no task.

In an editor over [ACP](./acp.md#slash-commands), `/task` takes the same words and answers in the
conversation, with no model call: the listing as `meka task list` prints it without its `Session`
column, one task as `meka task show` prints it, and a cancel in a line. Other words after `/task`
go to the model as typed. `/task` answers while a turn runs too.

Under `meka serve` the turn that delivers an outcome is on the session's
[event feed](./http-api.md#the-session-feed), opening with a `turn.started` whose `source` is
`background`, so a client watching the session sees the report arrive and the agent act on it. One
read inside a running turn is a `task.reported` event on that turn, carrying the text the model
read.

Webhooks do not wait on any of that. Under `meka serve`, `task.finished` fires as soon as a task
reaches a terminal state, rather than when a turn gets around to reporting it, so a canceled task
is announced immediately, and one left running by a host that died is announced when the session is
next opened, which it was not before.

An outcome that rides a turn, or a round of one, is part of that turn, so `/rewind` over that exchange takes
the report with it. The task row is already stamped as reported and is not handed out again, so the
outcome is gone rather than redelivered. `meka session export` still has it: the log is append-only
(within `[session].turn_retention`, when set), and a rewind changes what the model sees rather than
what was recorded.

### From the shell

`meka task` reads the tasks of every session from a terminal, a session another Meka process has
open included:

```bash
meka task list [--session <SESSION>] [--status <STATUS>] [--format <FORMAT>]
meka task show <ID> [--format <FORMAT>]
```

`list` shows each task's id, its session, its status, the tool, how long it ran and what it was
started on, newest first. `--session` takes a session's id or a unique prefix of one and
`--status` one of `running`, `completed`, `failed`, `canceled` and `interrupted`; given both, a
task has to match both. `show` takes a task's id or a unique prefix of one among every session's
tasks and prints the task as `/task show` does, its whole result included. Under `--format json`
the listing is what `GET /v1/tasks` answers, and `show` prints one of its objects.

There is no `cancel`: a task runs in the process that has its session open, and is stopped there.

## Esc and Ctrl+C

**The first Esc or Ctrl+C cancels the turn only. Background tasks keep running.**

This is the shell's contract, where Ctrl+C signals the foreground process group and `&`-ed jobs survive. Losing a twenty-minute build to a keystroke aimed at the answer on screen is unrecoverable, and it is not what the keystroke meant.

Meka prints what survived so nothing is hidden:

```text
! Interrupted
• 2 background task(s) still running; stop them with `/task cancel --all`
```

A **second** press during the same turn stops them. Between turns, `/task cancel --all` is the route.

## Where it works

| Host | Behavior |
|------|-----------|
| Screen | Full. An outcome lands in a running turn at its next round boundary, else between turns |
| `meka serve` | Full, for sessions currently resident |
| ACP | Full, for sessions the editor has open |
| `--oneshot` | A round boundary of the one turn carries what has ended; the run waits for the rest before exiting |

A one-shot run exits with the turn, so there is no later turn to deliver into. A task that ends while the turn is still calling tools reaches the model at the next round boundary, as anywhere else. For the rest, rather than kill the work halfway through, the run waits for every outstanding task and then prints the outcomes on stderr; the agent does not see those, since its turn is already over. So a background call whose result the answer needs is worth keeping in the foreground under `--oneshot`.

Sub-agents (`agent_spawn`) deliberately cannot start background tasks. A sub-agent runs only inside its parent's call, and nothing opens a turn of its own for a report between follow-ups, so a task outliving that call would report to nobody until a follow-up the parent may never make.

## Concurrent edits

Background tasks make it ordinary for two agents to work in one directory at once. Meka does not lock anything: coordination is the orchestrating agent's job, exactly as it is between two people on one machine.

What it does do is make a lost race **visible**. `file_edit` records what a file looked like when it was read, and refuses an edit against a file that changed since:

```text
Tool error: file 'src/main.rs' changed on disk after you read it. Something
else wrote to it (a shell command, another agent, or the user). Read it again
before editing so you are not overwriting that change, or set force=true to
edit anyway.
```

This applies whether or not background tasks are enabled: a shell `sed -i`, or your own editor, produces the same situation.

A file served by the editor under [ACP](./acp.md) is checked against the editor rather than the disk,
since the bytes the agent saw were the editor's. The check is the same; only the thing it compares
against changes. See [read-before-edit](../tools/file-operations.md#file_edit).
