# Interactive mode

Start Meka without `--oneshot` to open the interactive screen:

```bash
meka
```

The screen takes over the terminal, the way an editor does. A session with nothing in it yet
opens on one line, two columns in: Meka's name and its version, with the commit the binary was
built from (`-dirty` for a tree with uncommitted changes) and `debug` for an unoptimized build
beside it when they say more than the version does. It stands while nothing but a warning
stands with it, and goes with the first prompt. The
conversation fills the screen from the top;
the composer sits at the bottom, a gray block with a bar of the permission level's color down its
left edge and half a row of the gray above and below the text, which
[`display.prompt_padding`](../configuration/config-file.md#displayprompt_padding) makes a whole
row or drops, here and on every prompt sent. The status row under the composer says,
on the left, what the next prompt goes under, the permission level in its color and the profile the
session runs on, then the session's working directory (shortened with `~`) and the
[project](./projects.md) it is on, while it is on one; against the right edge it shows the context
gauge (`128.4k / 1.0M (13%)`: tokens in context, the model's window, the share used) and
`2 background tasks` and `1 sub-agent` while any run.
[`display.status_row`](../configuration/config-file.md#displaystatus_row) picks the facts and
their order on each side, and can add the profile's model. Type and press **Enter**. What you sent stays on the transcript in the same gray
block, in white, behind the composer's bar in the color of the permission level its turn ran under
(red for a `!command`, gray while it waits for its turn to open, and for a prompt the log holds no turn for), and the answer streams in under it as it arrives, word by word, as rendered
markdown: a list item hangs under its marker, and a table's columns fit the window.

While the agent works, a row of its own appears above the composer, under the blank line that
always keeps the conversation off it: a spinner in column 0, then what the agent is doing
(`Working`, `Thinking`, `Answering` or `Using a tool`), how long the turn has run (`45s`,
`3m 23s`, `1h 2m`), and `Esc to stop`. The spinner stands still as `•` while the turn waits on
you, for an approval or a question, and the row goes when the turn ends. A `!command` has the
same row, as `Running command`, and as the wait while a question is open.
A hint the screen gives, such as `Copied 3 rows` or what a second Ctrl+C would do, stands for a
few seconds at the right end of the row above the composer, on the working row while there is one.

Everything on the transcript shares one left edge. Column 0 holds a glyph that says what a row is:
`▎` a bar down what you sent, in the color of the permission level it ran under (red for a
`!command`, gray while it waits for its turn), `•` something the agent or Meka did (a tool call, a
thinking block, a notice, a command's outcome), `▸` a folded run of steps or a closed compaction and
`▾` an open one, `!` a warning, `■` an error, and nothing for the answer itself. No glyph is an
emoji, so none is drawn as a picture. The text of every row starts in column 2 and stops a column
short of the right edge, which only the shade behind a prompt, an open run or a panel reaches. Color
is spent sparingly: an answer's emphasis is weight (bold is bold, headings are bold), the terminal's
cyan names things (inline code, a tool call, the checklist), structure (bullets, rules, the quote
bar) is gray, red and yellow mean an error and a warning, and the permission level's color marks
what runs under it. A diff tints the lines it removes red and the lines it adds green. A code block
sits on a gray shade of its own, and fenced code is highlighted from the same palette: comments
gray, keywords blue, strings green, numbers yellow, names of functions and types cyan. A code line
wider than the block folds at its edge, and a tab is drawn as four columns. The text is drawn in the
terminal's own colors, so the screen follows your terminal's theme. Fixed are the shades behind the
composer, a prompt, an open run and a code block, a diff's tints and the marks on its lines, the
white of a prompt's words, the gray of dimmed text on a shade,
and a picture's pixels.

A turn, its finished run of steps opened:

```text
▎
▎ summarize the project
▎

▾ Thought once, ran a command, read a file, used a tool  1 failed

• Thinking · The user wants a summary of the project state. I should look at…

• shell_execute ls -la && cat notes.txt
  └ total 12
    drwxr-xr-x 2 k4yt3x k4yt3x 4096 Oct 11 09:55 .
    drwxr-xr-x 9 k4yt3x k4yt3x 4096 Oct 11 09:41 ..
    … +3 lines

• file_read missing.txt  failed
  └ failed to resolve path 'missing.txt'

• checklist_add Review the conflict section, Write the summary

• Checklist
  └ › Review the conflict section
    □ Write the summary

  Project state
  Here is a quick overview of where things stand.
```

The transcript is drawn from what Meka knows, not written once and scrolled away, so what is on
screen can be changed after the fact: a thinking block or a tool call is a block that expands and
collapses, the whole transcript re-wraps when the window is resized, older turns load as you scroll
up, and you can type while the agent works.

## While a turn runs

Enter does not wait for the turn to end. What it does is the session's **send class**. While a turn
runs the empty composer names it: `Steer the agent`, `Queue a followup` or `Interrupt the agent`.

| Class | What Enter does |
|-------|-----------------|
| `steer` (default) | Posts the message to the session's inbox; the agent reads it at its next round, between two tool calls or after its reply |
| `followup` | Posts the message to the session's inbox for the next turn, which opens once this one ends |
| `interrupt` | Cuts the answer being streamed and hands the agent the message at once |

**Alt+S** cycles the class for this run;
[`display.send_class`](../configuration/config-file.md#displaysend_class) sets where it starts. The
prompt appears in the transcript with its class and reads `waiting` until the agent has read it, or
until it is withdrawn or given up on. Every class is an inbox item, so what waits survives leaving
Meka: resumed, the session shows it waiting again, and a turn reads it. Several followups typed during
one turn are read together by the next, and what waits rides on a prompt you type from its opening.
Words typed at the instant the session opens a turn of its own on what waited become a followup of
that turn.
A slash command that would have to wait on the turn is refused while one runs; see
[Slash commands](#slash-commands).

The steer and interrupt classes are the inbox the HTTP API exposes; see
[the inbox](./http-api.md#the-inbox) for what each one does inside the turn.

Whatever waits in the session's inbox while no turn runs gets a turn of its own: a steer typed too
late for the turn's last pause is answered as that turn ends, a [schedule](./scheduling.md)'s fire
as soon as it is queued, and a message another process wrote into the inbox within a
[`[schedule].poll_interval`](../configuration/config-file.md#schedule). A fire is a stage direction
where the model read it, above the reply of the turn it opened or, read by a running turn, below the
tool calls of the round it followed:

```
• Schedule d06b0911 fired 3s late, replacing 2 missed occurrences: Check the deploy and report
```

The lateness is said as it happens, and a resume says `Schedule d06b0911 fired: Check the deploy
and report` in the same place. When a turn opened on what waited fails in a way waiting can change,
a row says when it is tried again, `• Trying the message again at 2026-11-15 12:52:46 +00:00` or
`• Trying schedule 9110f7d2's fire again at 2026-11-15 12:38:38 +00:00`; one given up on says why,
`! Gave up on a message: <reason>` or `! Gave up on schedule ebb6897f's fire: <reason>`.

When the turn ends, a row closes it, in the same dim register as the other stage directions:

```
• Finished at 19:28 after 19m 19s
```

The opening words say how the turn ended (`Finished`, `Interrupted`, `Failed`, or, for an answer
that stopped short of being one, `Hit the output limit`, `Hit the context window`, `Declined by the
model`, `Stopped by a content filter` or `Stopped for an unrecognized reason`), and
[`display.turn_end_summary`](../configuration/config-file.md#displayturn_end_summary) picks the
facts after it: the time, the duration, the tokens used. A resumed session closes every recorded
turn the same way, so the scrollback says when each one ended. A reply inside the turn that made
calls and stopped the same way says so in a row of its own, `Reply hit the output limit`, since its
calls run and the turn goes on.

When the provider says why a reply stopped, as Claude does when its safeguards decline a request,
its sentence is a warning row of its own under the reply, in the provider's words, live and on a
resume. A link in it reads as its words and then where it goes:

```
! Cyber safeguards flagged this message. If this is legitimate security work, you can apply for the Cyber Verification Program: https://…
• Declined by the model at 19:17 after 1s
```

A reply that held nothing to read and made no call, and whose provider said nothing of why, says
`The model returned no answer` instead.

## Expanding and collapsing

Reasoning shows as one dimmed `• Thinking · …` row: the first words of the block once it has
ended, or the token count when the provider reports only that. While a block streams it shows open,
so you can read the model's reasoning as it arrives, and it folds to its row once the model moves on
to its answer or a tool call. A block that ends while you are scrolled up stays open until you are
back at the bottom, and one you toggle while it streams stays as you leave it. With
[`display.expand_streaming_thinking`](../configuration/config-file.md#displayexpand_streaming_thinking)
`= false`, a streaming block is its row alone, showing its latest line.

A tool call is its name and the one argument that identifies it, `• file_read notes.txt`. A path
is shown as the status row shows the directory: relative to the working directory under it, with
`~` for your home directory. An MCP tool's `mcp__server__` prefix is dimmed, and it is shown by the
first of the call's arguments that is text, else the first that has a short form (a number, a
flag). A shell command is highlighted as code: its first line on the row, the
next two on a `│` bar under it, then a count of the rest, or the one line left where only one is. A leading `cd` into the working directory, which does
nothing there, is dimmed. A call that failed says so on its row in red: `exit 2` for a command, with
the code it exited with, `failed` for anything else, a command stopped before it exited among them.

Under the call, behind a `└`, is the opening of what it produced: the lines up to the first blank
one, at most three, each cut at the edge, and a count of the rest, or the one line left where only
one is. A listing shows its header and
first row, and a file its first lines; what a tool wrote for the model after its payload is counted
rather than shown, and the directions Meka writes into a result for the model are left out. What a
tool said of a failure is red; a command's output is its output, however it exited, unless it was
stopped before it exited.

A call that changed a file, a memory or a skill (`file_write`, `file_edit`, `memory_write`,
`memory_edit`, `skill_write`, `skill_edit` and the two deletes) draws the change as a diff in place
of the words the tool wrote. The line before, the line taken out on a red tint with its old
number, the line put in on a green tint with its new number, the line after, and `…` between
hunks; a tinted line's number and sign are in the tint's light shade. Its row
counts the change, `+1 -1`, and the arguments the diff already shows are left out of its expanded
block. A memory's diff is over the text `meka memory export` writes, so a reworded description is
one changed line of frontmatter, and a delete is every line on red. Collapsed, a change gets
twenty lines rather than the three of plain output, so a small edit shows whole and a rewrite shows
its first lines and a count. A result keeps about 30 KB of a change's lines, and counts the rest.

Either expands to the whole thing: the full reasoning, or every argument of the call wrapped in full
and all of its output. The reasoning stands a blank row under its `• Thinking` label. A call's row
drops its summary once the arguments are under it; they hang on a `│` bar from the row down to the
`└` of the result, a shell command first, behind `$`, highlighted and wrapped whole. Nothing in an
expanded block is cut.

A resumed session draws every call as it was drawn live: the diff, the code a command exited with
and the checklist are recorded with each result. A command whose output was too large to keep
inline is the exception: live, its row keeps the end of what it streamed; resumed, it shows the
opening the result keeps.

- **Click** a block to toggle it. A block lights up under the mouse, which is the hint that it
  opens. The light goes out once the mouse has rested for three seconds, or the terminal loses
  focus: a terminal does not say when the mouse leaves its window.
- **Ctrl+T** shows or hides every thinking block at once, the one streaming included; while they
  are shown, a new block stays open after it ends. **Ctrl+O** expands or collapses every tool call,
  and opens or folds every run of steps with them.
- **Alt+Up** and **Alt+Down** pick a block out from the keyboard, newest first; **Enter** or
  **Space** toggles the picked one, and **Esc** lets go of it.

Everything else on the transcript is what it was when it happened: the prompts, the checklist as
it stood (the item in progress marked `›`, the rest `□`, a deferred one `»` with its reason),
the notices, the stage directions, `! Interrupted` where a turn was stopped, and what a failed turn
failed on, in the words the turn's record keeps, live and on a resume alike; live, what the error
itself says beyond them follows under them, the provider's own text first, which the record leaves
out. A slash command's answer is not on the transcript at all; see
[Slash commands](#slash-commands).

## Folded steps

The thinking and tool calls the agent works through show as they happen. Once it writes something
after them, or its turn ends, each run of them folds into one row that says what it did, in the
order it first did each:

```text
▸ Thought 3 times, ran 5 commands, read 2 files  1 failed

  Everything works from the new location. Now a top-level README so the layout is self-explanatory.

▸ Ran 2 commands, used a tool
```

How many of its calls failed follows in red. A run of one step stays as it is, and a change to a
file, a memory or a skill, or an `agent_spawn` or `agent_followup` call, never folds: it stands
between the runs around it. A change that failed changed nothing, and folds. A run whose call is
still at work stays open, and a run that finishes while you are scrolled up is left as it is until
you are back at the bottom, so what you are reading does not move.

Click a run's row, or pick it with **Alt+Up** and press **Enter**, to open it under its row, and
again to fold it. A folded run's row starts with `▸`, an open one's with `▾`, and an open run sits
on a shade of its own from its row through its last step, so what it holds is told from what
stands around it. A resumed session opens with every finished run folded.
[`display.fold_steps`](../configuration/config-file.md#displayfold_steps) `= false` leaves every
run open until you fold it.

## Images

An image goes with the next prompt. Paste or drag a path to an image file (`png`, `jpg`, `gif`,
`webp` or `bmp`) onto the composer and the file is attached, or press **Ctrl+V** to attach the image
on the clipboard. Meka reads that from the operating system, since a terminal pastes text alone, so
it needs a display on the machine Meka runs on and does not work over SSH; a path does. Each
attachment is a chip above the text, in the order attached, marked `reading` while the image is
read beside the screen; **Backspace** on an empty composer drops the last one. **Enter** sends them
with the words once every one is read; pressed before then, it sends nothing and the row above the
composer says an image is still being read. A photo is drawn the way up it was taken, and so is a
copy Meka makes of it for the model, shrunk or converted; one sent as it is keeps the orientation it
records, for the provider to read. A skill or an MCP prompt typed with them takes them; any other
command is refused while they are attached. A prompt, a skill or an MCP prompt that cannot run, or
whose turn cannot start, gives the images back to the composer, and the line with them unless
something has been typed since. The profile has to accept images (`[profiles.<name>].vision`), the
limits are the HTTP API's, and an image waits for the turn to end rather than riding on a steer.

The transcript draws each image sent, live and on a resume, in colored half-block characters, two
pixels to a row: scaled down to the text width and at most 20 rows, its proportions kept, and
transparent pixels left as the terminal's background. It works in any terminal with 24-bit color,
over SSH and inside tmux, at the resolution the cells allow, which shows an image's layout and
colors but not its small text. An image whose pixels do not decode, or with nothing in it opaque
enough to draw, is the row `[image 1280x720]`, with the size its header states, or `[image]`.

## Scrolling and the mouse

The wheel scrolls the transcript, a row for each event your terminal sends
([`display.wheel_rows`](../configuration/config-file.md#displaywheel_rows) moves it more); **PgUp** and **PgDn** scroll it half a screen, **Ctrl+Home** jumps
to the top of what is loaded and **Ctrl+End** to the end. The view follows new output while it is
at the bottom. Scrolling up pauses that, and `↓ back to bottom` appears in the row above the
composer, on the working row while the agent works, until you return: click it (it turns white
under the mouse), press **Esc**, or send a prompt.

Once an answer has pushed your prompt off the top, the prompt's first line sticks there as a bar.
Click it and the prompt comes to the top of the view, with the prompt before it stuck in the bar's
place, so clicking on walks back through the conversation one prompt at a time.

The screen opens on the last page of the session's history and reads the page above it whenever you
scroll near the top, so a resumed session shows its last turns at once and the first scroll up
reaches the ones before, however far back the session goes. What is held is bounded: scrolling far
up lets the newest pages go, and scrolling back down reads them again; returning to the bottom
always shows the end of the history with this run's rows after it. Older history shows the
conversation the log records, with a row for each compaction that opens to what it did;
the turns a [rewind](#rewind) dropped are left out, and one row in their place says how many went.

The screen captures the mouse so that the wheel, a click and a drag reach it. A click in the
composer puts the cursor on the character under it, and one on its padding on the nearest. Dragging
over the transcript selects the text it covers, and releasing copies it: to the terminal's own
clipboard through the OSC 52 sequence, which works over SSH and inside tmux where they allow it,
and to the system clipboard where Meka can reach one. The row above the composer says how many rows
went. What
is copied is the text, not the screen: each row from the text edge, without the gutter's marks, and a code
block's code as it was written, a line folded at the edge coming back as one line, its indentation
its own, and the block's shading adding nothing. The terminal's own selection still works with its modifier held (**Shift**; **Option** in iTerm2, **Fn** in
Terminal.app). Set [`display.mouse = false`](../configuration/config-file.md#displaymouse) to
leave the mouse to the terminal entirely; the keyboard still scrolls and toggles.

Inside tmux, the wheel needs tmux's own mouse mode (`set -g mouse on`), and the screen hears of
the terminal losing focus only with `set -g focus-events on`.

## Keys

| Key | Action |
|-----|--------|
| Enter | Send, or post to the inbox while a turn runs |
| Alt+Enter, Ctrl+J, Shift+Enter | Insert a newline; Shift+Enter where the terminal speaks the kitty keyboard protocol |
| Shift+Tab | Cycle the permission level, skipping any not in `[permissions].enabled` (by default none &rarr; read &rarr; workspace &rarr; unrestricted &rarr; none) |
| Alt+S | Cycle the send class |
| Tab | Fill in the picked completion and keep typing; open the list again after Esc |
| Up, Down | Move the pick while the completion list is open; otherwise move the cursor a row, and from the composer's first and last row recall what you sent before |
| Ctrl+R | Search what you sent before; Ctrl+R again steps to the next match |
| Ctrl+S | Open the [sessions screen](#the-sessions-screen); Ctrl+S again closes it |
| Ctrl+V | Attach the image on the clipboard to the next prompt |
| Ctrl+T, Ctrl+O | Show or hide every thinking block; expand or collapse every tool call and run |
| Alt+Up, Alt+Down | Pick a block; Enter or Space toggles it, Esc lets go |
| PgUp, PgDn, Ctrl+Home, Ctrl+End | Scroll the transcript; older turns load as you reach the top. While a panel is open, or a question whose message is longer than its rows, they scroll what it shows |
| Esc | Close the completion list or a panel (`q` closes a panel too); stop the turn, then the background tasks, then leave (see [Interrupting the agent](#interrupting-the-agent)); when nothing runs, back to the bottom, let go of a picked block |
| Ctrl+C | The same ladder as Esc while the agent works; clear the composer when idle, or climb the ladder from an empty one |
| Ctrl+D | Leave, when the composer is empty |
| Ctrl+L | Redraw the screen |

The composer takes the usual editing keys: Ctrl+A and Ctrl+E for the ends of the line, Ctrl+K and
Ctrl+U to kill to either end, Ctrl+W to kill a word, Alt+F and Alt+B to move by word, and the arrow
keys. A field of one line (the recall search, an MCP form's field, the filter and the title on the
[sessions screen](#the-sessions-screen)) is typed at its end: Backspace takes a character back, Ctrl+W a word and
Ctrl+U all of it. The composer grows as you type, up to a third of the screen, and scrolls inside
after that: a thumb in its right margin shows where its rows stand in the text, and the wheel over
it scrolls the text. The cursor stays in view, so it comes along when the scroll would leave it
behind.

### Recall

What you send is saved to the store as a recall entry, so Up, Down and Ctrl+R recall what you typed
in **any previous run**. A brand-new `meka`, a resumed `meka -r`, and the current session all share
one recall. Multi-line prompts are kept whole, and only the most recent entries are kept (older ones
are pruned). Recall is separate from the conversation itself; [`meka recall`](sessions.md#recall)
lists and clears it.

Up recalls from the composer's first row and Down from its last, counting rows as they are drawn:
in a prompt that wraps, the arrows move the cursor through its rows first. What you were typing
comes back when Down passes the newest entry. A recalled prompt left as it came, the cursor at its
end, is walked past with one key however many rows it takes; move the cursor into it, or edit it,
and the arrows move inside it.

## Slash commands

Commands start with `/` and a command's name: a word of letters, digits, `-` and `_`, or `?`. A
name Meka does not know is refused, so a mistyped command costs no turn. Anything else after the
`/`, such as a pasted path or a compiler's `/home/…/crypto.cpp:417: error`, goes to the agent as
words, and so does any line that opens with a space: ` /etc is full` sends `/etc is full`, and
` exit` sends `exit`. `/help` shows this table, with the `/mcp` subcommands beneath `/mcp` and
the shortcuts below it. A command is not echoed on the transcript. What a command has to *show*
(`/help`, `/status`, a listing) opens in a **panel** in place of the composer: Up, Down, PgUp,
PgDn and the wheel scroll it, its footer says how many rows are above and below, **Esc** or
**Enter** closes it, and nothing of it stays on the transcript. What the screen holds the answer to
works at any time, a turn running or not: the
listings and pickers (`/skill`, `/memory`, `/schedule`, `/task`, `/session`, `/subagent`, `/help`,
`/log`), the
settings (`/permission`, `/approvals`), `/task cancel` and `/schedule cancel`, and `/exit`.
A change of level or approvals takes effect once the session has served it, a moment after the
key, and is refused when the session's row cannot record it.
`/status`, `/usage`, `/import`, `/mcp` and its verbs work while a turn runs too, but
not while the screen still waits on an answer of its own (a slow `/usage`, an `/mcp login` waiting
on the browser, a switch, a reload): they are refused then, in a panel naming what it waits on. A
command that needs the agent's turn to be over (`/compact`, `/rewind`, `/export`, `/cd`,
`/profile <name>`, `/project open <name>` and `/project close`), and one that leaves the session or
opens a turn of its own (`/fork`, `/skill <name>` and an MCP prompt), is refused
while a turn runs, in a panel naming it: stop the turn with Esc first, or wait for it to end.
`/fork` is refused as well while the session
still runs a background task or a sub-agent, which reports to the session it started in; the panel
says how to stop them. A resume on the [sessions screen](#the-sessions-screen), and the removal there
of the session the screen is on, are refused in both cases too, on that screen, and `/session` and
`/subagent` themselves while a `/fork` is under way. What a command *does* (set a level, change directory,
cancel a schedule) is one dimmed `•` row on the transcript. What a command has to *say back* instead, a
refusal, a failure or an empty list, is a panel as well, closed with Esc, and leaves no row.
`/log` opens the last few hundred log lines at every level, newest last, whatever `-v` lets onto
the transcript: a warning is a row as it happens, and the debug lines around it are there to read
without restarting.

A bare `/permission`, `/approvals`, `/profile` or `/project` is a **picker**: the choices in
a panel with the cursor on the current one, Up and Down (or **j** and **k**) to move it, PgUp and
PgDn to move it by a page, Ctrl+Home and Ctrl+End to the ends, **Enter** to apply, **Esc** to leave
it as it was. With an argument each sets the value directly. `/session` opens the [sessions
screen](#the-sessions-screen). A bare `/skill`, `/memory`, `/task` or `/schedule` is a picker too: the skills and
memories by name and description, the tasks and schedules by id with what each is doing (a schedule
that cannot fire is marked `held`), and **Enter** runs the picked skill or shows the picked memory,
task or schedule in full. A bare `/subagent` is a picker of the session's sub-agents, and **Enter**
opens the [sub-agent view](#the-sub-agent-view) of the picked one. A bare `/mcp` lists the
configured servers with their state, and **Enter** offers reconnect, login and logout for the
picked one.

| Command | Description |
|---------|-------------|
| `/help` (or `/?`) | Show this help message |
| `/exit` (or `/quit`) | Leave |
| `/session` | Resume, rename, pin or remove a stored session, on the [sessions screen](#the-sessions-screen) |
| `/subagent [show <id>]` | Pick one of this session's sub-agents to watch, or watch one by id, in the [sub-agent view](#the-sub-agent-view) |
| `/permission [level]` | Pick or set the permission level |
| `/approvals [on\|off]` | Pick or set whether calls above the level are submitted for approval |
| `/profile [name]` | Pick or set the profile this session runs on |
| `/project [open <name>\|close]` | Pick, open or close the [project](./projects.md) this session is on |
| `/compact [instructions]` | Summarize and compact the session, optionally saying what to keep |
| `/rewind [N]` | Drop the last N turns from the conversation (default 1) |
| `/export` | Export the current session as Markdown |
| `/import <file>` | Import a session from a JSON export |
| `/fork` | Fork this session and continue in the copy |
| `/cd [path]` | Change working directory (bare: back to where Meka started) |
| `/skill [name] [extra]` | Pick a skill to run, or run one by name with extra context |
| `/memory [name]` | Pick a memory to show, or show one by name |
| `/schedule [show\|cancel <id>]` | List this session's schedules, show one, or cancel one by id |
| `/task [show\|cancel <id>]` | Pick a background task to show; show or cancel one by id, or all |
| `/mcp <subcommand>` | Manage MCP servers and prompts |
| `/mcp list` | Pick a server to reconnect, log in or log out |
| `/mcp reconnect <server>` | Open a new connection to a server |
| `/mcp login <server>` | Run the OAuth flow for a server |
| `/mcp logout <server>` | Clear stored credentials for a server |
| `/mcp <server>:<prompt> [args]` | Render an MCP prompt as the next turn |
| `/status` | Show the session id, profile, model, context use and cumulative session stats |
| `/log` | Show the recent log lines, at every level |
| `/usage` | Show account rate-limit usage (subscription backends) |

Some of the grammar the table compresses: a bare `/mcp` is `/mcp list`, and the picker shows each
server the session's MCP client holds with its live state (`pending` / `connected` / `failed` /
`disabled`), and a reconnect of one still pending says its state; `/task cancel all` is
accepted for `--all`, and cancelling a task that has already finished says so; a schedule's row in
the `/schedule` picker says `held` when its gate says it cannot fire; `/schedule cancel`,
`/task cancel` and every `show` take an id or any unique prefix; `/cd ~`
still goes home; `/export` writes `session-<id>.md` in the directory Meka was started in, not the
one `/cd` moved to, and prints its full path; `/import <file>` reads a relative path from the
session's working directory, the one `/cd` moved to, and `~` as
home, as `/cd` does, imports the [archive](./sessions.md#importing-a-session) as
`meka session import` does without `--profile`, and names the root it wrote, which `/session`
lists, leaving the screen on the session it is on; `/skill <name>` prepends anything typed after the name to the skill body,
and the transcript shows `Running skill '<name>'` with those words under it, live and on a resume,
as it does `Running prompt '<server>:<prompt>'` for an MCP prompt;
`/memory` lists memories most important first; `/mcp login <server>` puts the authorization URL
as a question in the composer's place, with one field for the callback URL pasted from the
browser's address bar when the browser cannot reach Meka, and Esc on it ends the login.

Typing `/` opens the list of commands above the composer, each with its description, and the list
narrows as you type. **Up** and **Down** move the pick, **Enter** runs the picked command, **Tab**
fills it in so you can go on to an argument, and **Esc** closes the list until you type again. An
argument's list opens the same way: permission levels for `/permission`, `on`/`off` for
`/approvals`, configured profile names for `/profile`, `open` and `close` then the project names
for `/project`, installed skill names for `/skill`, the
subcommands and configured servers for `/mcp`, and directory paths for `/cd` (Tab after a completed
directory drills into its subdirectories).

### `/status`

Shows the session's id and its resolved model parameters, followed by its cumulative counters, in
a panel:

```
/status
  Session:         550e8400-e29b-41d4-a716-446655440000
  Profile:         work
  Account:         claude (claude-subscription)
  Model:           claude-opus-5-6
  Context:         128.4k / 1.0M (13% used, 871.6k left)
  Effort:          xhigh
  Thinking:        adaptive
  Turns:           23
  Compactions:     2
  Input tokens:    234.5k  (cache hit: 92%)
  Output tokens:   12.1k
  Redactions:      2 (12 images, ~38.0 MiB freed)
  Messages:        47
```

`Session` is the id `meka -r` and `meka session` take; a session nothing has been said in has none
yet. The block under it reports what the session actually resolved to, in the order
[`[profiles.<name>]`](../configuration/config-file.md#accounts-and-profiles) declares the same
fields, so the two can be read side by side: the `Profile` with its account and backend, the `Model`, the
`Context` window, the reasoning `Effort` sent on the wire (omitted when nothing is sent, so the
provider applies its own default; `claude-subscription` sends `high` when the profile sets none),
and the `Thinking` mode. The rest are cumulative counters for the session.

`Context` is the live context-window occupancy: the total tokens of the most recent exchange (all input tiers plus output, i.e. what the next request re-sends minus your new prompt), against the active model's context window, with the percent used and tokens remaining. Use it to decide whether to `/compact` before continuing; after `/compact` it drops to the compacted size immediately. It reflects this session only; sub-agents spawned via `agent_spawn` have their own context and are not counted (a sub-agent's returned result is counted only once it lands in this session as a tool result). It is shown from the start, at `0 / <window>` before the first turn, since the window is your `context_window` setting (or the documented default) and this is where you confirm it took effect; it is omitted only when the window is unknown. The status row shows the same gauge at its right edge; [`display.status_row`](../configuration/config-file.md#displaystatus_row) drops it or moves it among the readings there.

`Input tokens` (and the other cumulative counters) is the total billed across every turn of the whole session. These totals are persisted, so resuming a session with `meka -r` continues them rather than restarting at zero.

`Compactions` is how many times the conversation has been summarized, whether automatically, by `/compact` or at the agent's request. It is counted from the session's history, so it survives a resume, and each one puts the earliest detail one more summary away from the original.

`cache hit` is the share of input tokens served from the prompt cache rather than re-sent at full price, on every backend that reports one (Anthropic's cache tiers, OpenAI's `cached_tokens`, Google's cached token count). It should climb and stay high: Meka keeps everything that changes mid-session out of the cached prefix, so a steady session re-reads the cache instead of rewriting it. The figure is arithmetic as much as it is health: every new token (a tool result, the model's own reply) is written to the cache once and read on each later request, so the session-wide share starts at zero, passes 90% around the fifteenth request (each tool call is a request) and keeps climbing from there; a low figure on a short session is not a miss. Expect it to drop once after a `/compact` (which rewrites the head of the conversation) and to recover on the following turns. A profile with [`cache_control = false`](../configuration/config-file.md#cache_control) on an endpoint that caches only what is marked reads zero here by design.

`Redactions` reports any times an Anthropic backend had to drop the oldest tool-result image blocks because the request body would have exceeded the profile's `max_request_bytes` (30 MiB by default, held under Anthropic's own 32 MiB limit). A non-zero count indicates the cache prefix was invalidated for the redacted messages.

### `/usage`

Fetches the account's current rate-limit usage from the account the session's profile bills and shows each rolling window with its percentage used and reset time, in a panel:

```
/usage
  5-hour (session)   [#---------]   8% used  (resets in 4h 12m, 2026-07-02 02:10 +02:00)
  Weekly             [----------]   2% used  (resets in 22h 50m, 2026-07-02 13:00 +02:00)
  Weekly (Fable)     [#---------]   9% used  (resets in 22h 50m, 2026-07-02 13:00 +02:00)
```

This is distinct from `/status`, which reports this session's own token counters. `/usage` queries the upstream service for your whole-account subscription limits. It works only for the subscription backends, which expose a usage endpoint (`claude-subscription`'s 5-hour and weekly windows, and the share of the week a model is held to; `chatgpt-subscription`'s primary/secondary windows plus plan and credit balance; `google-ai-subscription`'s five-hour and weekly windows for each model group). For an API-key backend it prints a short note that usage is not available there instead. The same command is available under ACP.

### `/compact`

The `/compact` command asks the LLM to summarize the entire conversation, then replaces the messages the model sees with that summary alone: a compaction you ask for keeps no turn verbatim, so the next stretch starts from the summary. The automatic compactions and the ones the agent asks for may keep recent turns after it. This is useful for long sessions that are approaching the context window limit or becoming expensive.

After compacting, the session continues with the summary as context. The pre-compaction messages are never deleted: they stay in the underlying event log on disk (the model just no longer sees them). `meka session export` walks that full log, so an export always contains the entire conversation including the compacted-away turns, with a marker at each compaction point.

Every compaction, this command's and the automatic ones, leaves a boundary on the transcript: a dim rule across the screen labeled `→← Context compacted`. While one runs, the working row reads `Compacting the conversation`. The rule starts with `▸`: click it, or pick it with **Alt+Up** and press **Enter**, to open what the compaction did on a shade under it. First comes what set it going (`Compacted the conversation on user request`, `Autocompacted the conversation after context usage crossed the ceiling`, `The agent compacted the conversation`), then what departed from the ordinary case, when anything did: that no recent turns were kept after the summary, so the summary is all the agent has of the conversation, or that the standalone summarizer wrote it rather than the agent. Then the checkpoint turn's thinking and calls (the memories it wrote, with their changes), each of which opens on its own as any call does, and last the summary the agent now reads in place of the conversation. A compaction whose record holds no checkpoint turn opens to the names of the memories its checkpoint wrote and its summary. A resumed session shows the same rows, read back from the log.

### `/rewind`

`/rewind` drops the most recent turn from the conversation, so the model no longer sees it or your prompt that started it. `/rewind N` drops the last `N`. The cut always lands on a turn boundary, so a tool call is never separated from its result. A compaction summary is never taken: it stands for the turns before it, which no rewind can give back, so `/rewind` reaches back as far as the first turn after the summary and no further. The rounds a compaction kept from the middle of a turn count as that turn.

The dropped turns leave the screen too, now and whenever the session is resumed, and one row in their place says how many went. Nothing is deleted, though: like `/compact`, the turns stay in the event log on disk, and `meka session export` still shows them with a marker where the rewind happened.

Use it to take back a prompt that sent the agent down the wrong path without paying for a summary, or to recover a session the provider has started rejecting. Meka repairs a rejection it causes itself (see below), but content that entered the conversation earlier is out of its reach; rewinding past it is the way back. `meka session rewind <id>` does the same to a session you are not currently in.

### Recovering from a rejected message

Providers validate the whole conversation on every request, so one piece of content they reject would otherwise fail every later turn as well, permanently. When that happens, Meka strips the offending content from what it added this turn, retries once, and hands the model the provider's own complaint as a failed tool result so it can adapt rather than silently losing the data. If the retry is rejected too, the original content goes back untouched and the turn reports the provider's error.

A mislabeled image already committed to the session is repaired when you resume it, without a provider round trip. For anything further back, use `/rewind`.

### Recovering from a call that got no answer

A rejection is one thing the provider says; a request that never got a usable reply at all is another. A connection that fails or is reset while the request is going out is retried with backoff (up to twice, waiting 1s then 2s), and so is a response body that could not be read back. The turn continues as if the failed attempt had not happened, and nothing about it enters the conversation. Only when the retries run out does the turn report the error.

Worth knowing what a retry can cost. When the failure was a body that could not be read, the provider had already generated the response and billed you for it, so the retry pays a second time. Meka does it anyway, because the alternative is losing the turn for content you have already been charged for once, but it is not free.

One failure is not retried, because the next attempt is known not to be worth making: a request Meka could not build, which points at whatever went into it, most often a `base_url` that is not a URL or a stored credential carrying a character that cannot go in a header. A redirect is never followed at all: the endpoint's answer is reported with where it pointed, and the fix is to set `base_url` to that endpoint. A reply, or one streamed event, larger than 64 MiB is refused for the same reason: an endpoint answering with something that size is not answering the request.

Retrying is bounded by time as well as by count, and the time bound is the one that usually decides. A failure that takes the full idle timeout to arrive costs five minutes, which spends the whole budget, so a stream that hung is reported rather than tried again: retrying is for a failure that was cheap, and a provider that went silent for five minutes has already taken more of your turn than a second silence is worth. Without the bound at all, three slow failures would be fifteen minutes of waiting on a turn that fails anyway.

The bound stops a *new* attempt starting rather than capping the total, so the worst case is a failure arriving just under the five minutes and permitting one more full-length attempt after it, for about ten in total.

### The sessions screen

`/session`, or Ctrl+S from the composer, opens the **sessions screen**: every stored root session, in place of the transcript and the composer until it is closed. It is where the screen resumes, renames, pins and removes sessions; from the shell, [`meka -r`](../configuration/cli-options.md) and [`meka session`](./sessions.md) do the same.

The sessions stand in groups. The [pinned](./sessions.md#pinning-a-session) ones come first, newest pin on top; then each [project](./projects.md)'s under the project's name, the project used last first; then the sessions on no project, as `No project`. Inside a group the sessions stand newest first, by when each was last changed, and the group's heading counts them. Every group lists all its sessions, and the list scrolls with the cursor.

A row is a session's title, then its working directory, its profile and how long ago it was last changed, in columns that follow the longest title; a narrow terminal drops the directory column, then the profile. A green `●` marks the session the screen is on, which is where the cursor stands as the sessions screen opens. Under the list, the row above the keys says the rest of the session under the cursor: its id, as `meka -r` and `meka session` take it, its project, its turns and when it was created. What the sessions screen has to say back, a refusal above all, stands over that row until the next key, click or turn of the wheel, on as many rows as its words take.

| Key | What it does |
|-----|--------------|
| **j** / **k**, **Down** / **Up** | Move the cursor |
| **Ctrl+D** / **Ctrl+U** | Move it half a page |
| **PgDn** / **PgUp**, **Ctrl+F** / **Ctrl+B** | Move it a page |
| **g** / **G**, **Home** / **End** | To the first row, or the last |
| **]** / **[**, **Tab** / **Shift+Tab** | To the next group, or back to the head of this one and then of the one before |
| **Enter** | Resume the session under the cursor |
| **r** | Rename it |
| **p** | Pin or unpin it |
| **Space** | Mark it for removal, or unmark it, and move on |
| **d** | Remove the marked sessions, or the one under the cursor when none is marked |
| **/** | Filter the list |
| **Esc** | Back out: of the filter, then of the marks, then of the sessions screen |
| **Ctrl+C** | Leave the field or the question; from the list, close the sessions screen, unless a turn or a `!command` runs, or a `/` command is still being answered behind it: then it is the stop it is on the transcript |
| **q**, **Ctrl+S** | Close the sessions screen; Ctrl+S from the filter too |

The wheel moves the cursor, and a click puts it on a row.

**Enter** switches the screen to the session: the lock moves with you, and the session you left stays as it was. It is refused while a turn runs, while the session on screen still runs a background task or a sub-agent, and for a session another Meka process holds. The refusal is said on the sessions screen, which stays, with its marks and its place. On the session the screen is already on, Enter closes the sessions screen. A session another process removed since it was listed leaves the list when Enter, **r** or **p** finds it gone.

**r** opens a field on the last row: type the [title](./sessions.md#titling-a-session), **Enter** saves it, and **Esc** leaves it as it was. The field starts from the title a person set, and empty for a session labeled by its first words; an empty title labels the session by its first words again. It takes as many characters as a title may have. A title moves no session. A pin moves one into the pinned group, or out of it to its project's, and the cursor stays in its place, on the session after it, or on the one before when it was the last of the list. A removal leaves the cursor the same way.

**Space** marks sessions, each with a `+` and drawn in yellow, and **d** asks once about all of them, or about the session under the cursor when none is marked: **y** removes them with their sub-agents, and any other key keeps them. The sessions being removed are dimmed and take no key until the store has answered for all of them, and the last row counts them. Leaving Meka meanwhile, by Ctrl+D or `/exit`, waits for the removal and says so, and stays if a session could not be removed; leaving a second time does not wait, nor does the third Ctrl+C, and the sessions not yet removed stay. A session another Meka process holds is refused and stays listed, as [`meka session remove`](./sessions.md#removing-sessions) refuses it.

Removing the session the screen is on moves the screen to a new session first, as Meka opens one when started without `-r`: in the directory it was started in, under the `--profile`, `--project` and `--permission` it was started with, if any. The sessions screen stays open to go on from. Like a resume, it is refused while a turn runs or while that session still runs a background task or a sub-agent, and the session stays.

**/** starts typing a filter on the last row. The list keeps the sessions whose title, directory, profile or project holds the text, whatever the case, and **Enter** resumes the first, or the one the arrows moved to. **Esc** stops the typing and keeps the filter, so the other keys act on what it shows; **Esc** again clears it, the cursor staying on its session.

While a turn runs behind the sessions screen, a question from the agent's side (an approval prompt, a server's form) takes its place, as it takes a picker's. An answer to a command typed before it opened does not: it is said on the sessions screen, its first line alone.

### The sub-agent view

`/subagent` lists the sub-agents the session has spawned, newest first, each one's own sub-agents indented under it. A row is a sub-agent's id, shortened as `meka session list` shortens ids, then `running` or `finished`, then the first words of its task. It works while a turn runs, which is when a sub-agent is at work. **Enter** opens the **sub-agent view** of the one under the cursor; `/subagent show <id>` opens one directly, by its id or any prefix of it that names one sub-agent of the session.

The view takes the place of the transcript and the composer until it is closed. It shows the sub-agent's conversation as the transcript shows the session's: its task as the prompt it was, then its thinking, its calls and its answers, drawn as they arrive while it runs and read from its history once it has finished, with older rows loading as the view scrolls to the top. The last row names the sub-agent by its id, says whether it is `running` or `finished`, and gives the first words of its task and the keys. A sub-agent its parent sends more work to while its view is open is followed again: what the view showed stays as you left it, scrolled and unfolded, and what the sub-agent says next is drawn below.

The view only reads. Nothing typed in it reaches the sub-agent, which only its parent drives, and watching one changes nothing it does.

| Key | What it does |
|-----|--------------|
| **PgUp** / **PgDn** | Scroll half a screen |
| **Ctrl+Home** / **Ctrl+End** | The top of what is loaded; back to the end |
| **Alt+Up** / **Alt+Down** | Pick a block; **Enter** or **Space** toggles it |
| **Ctrl+T** / **Ctrl+O** | Show or hide every thinking block; expand or collapse every tool call |
| **Esc** | Back to the list |
| **q** | Close the view |
| **Ctrl+C** | Close the view, unless a turn or a `!command` runs, or a `/` command is still being answered behind it: then it is the stop it is on the transcript |
| **Ctrl+L** | Redraw the screen |

The wheel scrolls, a click toggles a block and a drag copies, as on the transcript. Esc never stops the turn from here: it goes back to the list whatever runs.

The session goes on behind the view: its turn keeps running, and what it said meanwhile is on the transcript when the view closes. A question the session's work asks, an approval above all, a sub-agent's among them, takes the view's place, and its answer returns to the transcript. A sub-agent that is removed while its view is open takes the view with it, and the screen says so.

### `/fork`

`/fork` copies the current session and switches you into the copy, printing its id. Your conversation carries over untouched, so the branch happens exactly where you are; the original stops there and keeps everything up to that point.

Use it before trying a direction you might want to back out of, or before `/compact` if you'd rather keep the uncompacted conversation around. To go back, exit and resume the original with `meka -r <old-id>`.

The copy is a fully independent session with no link back to its source. (`/fork` only ever runs
against the session you are in, which is never a sub-agent, so the sub-agent case below cannot arise
here.) See [Forking a session](./sessions.md#forking-a-session) for exactly what it carries.

## Shell escape

Type `!` into the empty composer and it enters **shell mode**: the composer's bar turns red, the
status row reads `Run command in shell` in red in place of the level and the facts after it, and what you type runs as a shell
command on **Enter**, bypassing the model entirely. **Backspace** on the empty composer leaves the mode, and a recalled
`!cmd` comes back in it. Only the mode runs a command: a `!` pasted into the composer, or typed after
a space, goes to the agent with the rest of the line. On the transcript the command keeps its `!`:

```text
▎
▎ !ls -la
▎

  total 32
  drwxr-xr-x  5 user user 4096 Mar  4 10:00 .
  ...
```

The command runs in the session's working directory, so it follows `/cd`. Its output is captured
and shown in the transcript, colors included, with a line naming the exit status when it failed.
It runs beside the screen, which keeps drawing and shows on the working row how long it has run;
**Esc** or **Ctrl+C** kills it, with everything it started, and marks it `! Interrupted`; so does
leaving Meka, a hangup or SIGTERM included. (On Windows the shell alone is killed.) Its output keeps its
last 1 MiB and 10,000 lines, and a row says when more was let go. It reads nothing from the keyboard, and a command that needs the terminal itself (an editor, a pager) belongs in a
shell beside Meka. On Unix it runs without a controlling terminal, so a command that opens one (a
password prompt) fails at once.

## Exiting

You can leave Meka in any of these ways:

- Type `/exit` or `/quit`
- Type `exit` or `quit`
- Press **Ctrl+D** on an empty composer

Leaving while the agent is working stops the turn first, so nothing keeps running once the screen
is gone; a `!command` still running is killed, and background tasks are stopped on the way out,
with how many said. What waits in the inbox stays there for the session's next turn, whether Meka
is left this way or ended by a hangup, SIGTERM, or a terminal that goes away, which ends the turn as
a hangup does. A turn that ignores its stop does not hold the way out: a press or a signal bounds
it. On Windows, Ctrl+Break and closing the console window end Meka as those do.

The screen hands the terminal back as it found it. The session's id is printed on the way out
when [`display.show_session_id_on_exit`](../configuration/config-file.md#displayshow_session_id_on_exit)
says so; the conversation itself stays in the store, and `meka -r` reopens it.

## Interrupting the agent

Press **Esc** or **Ctrl+C** while the agent is running to interrupt it. A
[`!command`](#shell-escape) that runs is what a press reaches first: the press kills it and
touches nothing else, the turn included. With none running, the two keys count on one ladder, and
presses escalate:

1. The first press cancels the current turn: the request in flight is dropped and any shell command the turn spawned is killed. A compaction the turn was running stops with it, its summary request included; a `/compact` you asked for still gets its summary. Background tasks keep running, because a keystroke aimed at the answer on screen should not lose a twenty-minute build.
2. A second press during the same turn stops every running background task, records each as canceled, and says how many it stopped.
3. A third press leaves, the way `/exit` does: what was canceled is given its moment to unwind, the background tasks are stopped, and the exit status is 130.

Each press counts on the turn its stop found. A press made while the session has not answered the one before it, stuck in a call, counts at once, so the second and third presses still stop the background tasks and leave.

The count starts over with each new turn, so the first press of the next turn cancels that turn whatever happened during the last one, and it ends with the turn: a press during a wait that is not a turn (`/usage`, a stuck `/mcp reconnect`) starts a count of its own from the first step. When nothing is running, Esc goes back to the bottom of the transcript, and Ctrl+C clears a composer with text in it; on an empty one it counts on the ladder, so a second press stops the background tasks and a third leaves.

A question the agent asks replaces the composer until it is answered. An approval prompt is a
panel titled with the call, behind the sub-agent asking when a sub-agent asks
(`Sub-agent 3e9b51d0: file_write`), its arguments under it and four answers to pick from:
**Allow** (`y`), **Allow for the session** (`a`), **Deny** (`n`), **Deny for the session**, each
also reachable by its number; Esc denies. Every argument is there in full. When they are longer
than the panel, **PgUp**, **PgDn**, **Ctrl+Home**, **Ctrl+End** and the wheel scroll them while
Up and Down keep moving the pick, and the footer says how many rows are above and below, so a
long write or command can be read to its last line before it is answered.

A question from an MCP server opens under `MCP server '<name>':`, a row that stays in view
whatever the length of what the server says. A server that asks for a URL to be opened asks as
an approval prompt does, the URL first and whole, its message after, with
**Open in the browser** (`y`), **Skip** (`s`) and **Decline** (`n`) to pick from; only an `http`
or `https` URL is ever offered. An MCP form takes typed answers, one field at a time; Esc
declines. A message longer than either question scrolls with the same keys. Under a form whose
message fits, those keys scroll the transcript, as they do with no question open.

While any of these is open, Esc answers it rather than stopping the turn. Ctrl+C kills a running
`!command` and leaves the question open; with none running, it stops the turn, which withdraws
the turn's questions and an `/mcp login`'s paste field. A question a background task asked is not
the turn's: it stays to be answered. Questions are put one at a time: when two
tool calls dispatched together both ask, the second waits until the first is answered. A command's
answer that arrives while a question is open, the `/mcp` picker included, never takes the
question's place: it is said in the hint above the question instead. A question takes no answer
in the moment after it opens: a key already on its way to what was on screen is ignored, Esc
among them, since it would decline a question nobody has read. Ctrl+C still stops what runs,
when it was pressed where it is a stop: pressed to close the completion list, the recall search,
or a field or the question of the sessions screen, or while nothing runs, it is ignored in that
moment too. Text typed into an MCP form's field is kept.
