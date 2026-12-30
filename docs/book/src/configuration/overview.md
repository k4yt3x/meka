# Configuration overview

Meka is configured with named **accounts** and **profiles** in a config file at
`~/.config/meka/config.toml`, plus secrets kept in the store. An account is where a request
goes and who Meka is when it arrives: a backend, an endpoint, and the credential a login produced. A
profile is what Meka asks that account for: a model and every model-tied setting. The quickest way
to get started is to let the two command suites write both for you:

```console
$ meka account add claude --backend claude-subscription
$ meka profile add work --account claude --model claude-opus-5-6
```

The first command writes an `[accounts.claude]` table to the config file, runs the OAuth login
(or prompts for an API key, depending on the backend), and saves the secret to the store. The
second writes a `[profiles.work]` table naming that account. With one profile configured, it is the
default. The resulting config looks like:

```toml
default_profile = "work"

[accounts.claude]
backend = "claude-subscription"

[profiles.work]
account = "claude"
model   = "claude-opus-5-6"
```

See [Config file](./config-file.md) for the full reference and the
[`meka account`](../usage/accounts-and-profiles.md#meka-account-cli) and
[`meka profile`](../usage/accounts-and-profiles.md#meka-profile-cli) command suites.

## Required settings

To run a turn, Meka needs an active profile that names an account and a `model`, and a stored
credential for that account. If no profile can be selected, or the active profile's account has no
credential, Meka prints an error pointing at `meka profile add` / `meka account login`.

| Setting | Source | Named on the command line |
|---------|--------|---------------------------|
| Profile for an existing session | The session's own row | `--profile <name>`, which **repins** the row |
| Profile for a new session | `default_profile` in config, or the sole profile | `--profile <name>` |
| Profile for a sub-agent | The parent's, or the `profile` its `agent_spawn` call named when [`[subagents].agent_chosen_profile`](config-file.md#subagents) is on | none |
| Account | `[profiles.<name>].account` | none |
| Backend, endpoint, OAuth settings | `[accounts.<name>].*` | none |
| Model and every model-tied setting | `[profiles.<name>].*` | none |
| Credential (API key / OAuth) | The store, via `meka account add` / `login` | none |

## A profile is indivisible

A profile is a named bundle: the account it bills, the model, the profiles that stand in for it,
and every model-tied setting (`context_window`, `max_output_tokens`, `max_request_bytes`, `effort`,
`vision`, `deferred_tools`, `thinking`, `thinking_budget`, `cache_control`, `thinking_display`,
`encrypted_reasoning`, `reasoning_summary`, `cyber_access_program`, and the request
[`parameters`](./config-file.md#parameters)). A session selects one by name and records that name.
**Nothing overrides a field inside one.**

There is deliberately no `--model`, `--base-url`, `--thinking` or `--thinking-budget`. A flag that
moved one field of the bundle left the rest behind, so a session could run a 200K model while
gauging its context against the 1M window its profile still stated, and never auto-compact.

To change a setting, edit the profile:

```bash
meka profile set work model claude-opus-5-6
```

To run something different, make a second profile on the same account and select it:

```bash
meka profile add fast --account claude --model claude-haiku-5-5 --context-window 200000
meka --profile fast -p "quick question"
```

## Override layers

Profile selection is layered as follows; higher-priority layers override lower ones:

1. **The session's own row**: the profile it was created with. A session that exists runs on what
   its row says, whatever `default_profile` later becomes.
2. **`--profile <name>`**: on a new session this chooses what the row records; on a resume it
   **rewrites** the row, so the change holds for every later turn and from every surface. See
   [what a resume restores](../usage/sessions.md#what-a-resume-restores).
3. **Config file**: persistent accounts and profiles in `~/.config/meka/config.toml`.
4. **Built-in defaults**: permission defaults to `read`, streaming defaults to on.

There is **no environment-variable tier** for accounts or profiles; an ambient `OPENAI_API_KEY` or
`MEKA_PROFILE` has no effect (see [Environment variables](./environment-variables.md)).

## Credential resolution

The credential for a session's profile is loaded from the store, keyed by the profile's account
name. It is acquired interactively:

- `meka account add <name>` runs the OAuth login (`claude-subscription`, `chatgpt-subscription`,
  `google-ai-subscription`) or prompts for the API key (`anthropic-messages`,
  `openai-chat-completions`, `openai-responses`, `gemini-interactions`) when the account is
  created. On `claude-subscription` it first asks whether to sign in through the browser or
  with a [long-lived token](../providers/claude-subscription.md#long-lived-token).
- `meka account login <name>` re-acquires it for an existing account (rotate an API key, recover
  from a dead OAuth refresh token), keeping every setting on the account and every profile on it.
  Add `--api-key-stdin` to pipe the key in for scripted rotation, or `--token-stdin` for a
  long-lived token.
- `meka account remove <name>` deletes the stored credential and the account, once no profile names
  it.

Because secrets are keyed per account, two accounts on the same backend (for example, two Claude
subscriptions) keep independent credentials, and every profile on one account shares its login.

Deleting an `[accounts.<name>]` block by hand removes the settings but not the secret, which stays in
the store under that name. `meka account list` names any credential left that way, and `meka
account remove <name>` deletes it; see [Leftover
credentials](../usage/accounts-and-profiles.md#leftover-credentials).

## Why some settings have no config key

A few things are deliberately CLI-only, with no `config.toml` key and no environment variable.
`--additional-workspace-directory` is the current example: which directories a run works in is
a per-run scope, like the working directory itself, not a preference worth persisting. Writing it
into a file would make the boundary depend on where the file lives rather than on what you asked for
this time.

This is the same reasoning that keeps the working directory out of config, and it is the exception
to "config.toml is the complete source of truth": that rule covers persistent *settings*, and a
per-run scope is not one.


## When edits take effect

`meka` in the terminal reads `config.toml` and your instructions files at startup, so anything you
change applies from the next command. A long-lived host is different: `meka serve` and `meka acp`
read both **once**, when the process starts, and keep what they read for as long as they run.

Two consequences worth knowing:

- **`meka profile add` or `meka account add` while a server is running does not reach it.** The new
  entry is on disk and the listings show it, but `POST /v1/sessions` and ACP's profile picker
  answer "not configured" until the server is restarted. The same applies to editing an existing
  profile or account. The one exception is a write `meka serve` made itself: an account or profile
  added, changed or removed through [its own API](../usage/http-api.md#managing-the-installation)
  is served from the next session on, because the server reads the whole file again after each
  write of its own, which also serves an edit made in a shell before it.
- **`meka profile rename` while a host runs moves its sessions' rows at once, and the host only
  once it reads the file again.** Until then the next turn of a session it holds on the profile
  is refused as moved to a profile the host has not read, naming the remedy: a reload on
  `meka serve`, a restart of the screen, of `meka acp` or of a one-shot run.
- **Editing your instructions files does not reach it either.** They are read once and go into the
  cached prompt prefix that every session shares. The same exception applies: `instructions.md`
  written through `PUT /v1/instructions` is read again by the server that wrote it, for the
  sessions that open from then on.

Restart the server to pick either up, or ask `meka serve` to read the file again with
[`POST /v1/config/reload`](../usage/http-api.md#managing-the-installation), which applies the
accounts, profiles, MCP server entries and `instructions.md` as they stand, with `[thinking]` and
`[session].context_window`, which complete the profiles, an MCP server's credentials a shell
stored, and `[[serve.tokens]]`, and nothing else: not the `[mcp]` table's own keys, nor any other
section. A token removed or rescoped there applies to the next request, and a stream it holds
open ends once the token no longer grants what the stream reads. Its answer, and `GET /v1/config`, name in `restart_required` the sections the file has
changed since the server started that only a restart applies, and a reload refuses a file the
server could not start on, naming the setting. Everything else follows a live source and needs
no restart: skills are re-read per turn, memories per turn, and MCP tool lists follow the server.

A **rotated credential** needs neither a restart nor a reload, and the distinction matters if you
are rotating because a key leaked. Every turn resolves its session's profile again and rebuilds the
provider when the stored credential has changed since it was built, so `meka account login <name>`
from a second process reaches every session at its next turn, one already resident included. A turn
already running finishes on the provider it started with: on an **API-key** account it presents the
old key until it ends, and on the **OAuth** backends (`claude-subscription`,
`chatgpt-subscription`, `google-ai-subscription`) it takes up the stored bundle when it next
refreshes its token.

**To be certain a revoked credential is out of use, wait for the turns running when you rotated it
to end, or restart the host.**
