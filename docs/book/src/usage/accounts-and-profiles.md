# Accounts and profiles

An account is a backend, an endpoint and the credential a login produced; a profile is an account
plus a model and every model-tied setting. Both are written in `config.toml`, whose
[reference](../configuration/config-file.md#accounts-and-profiles) lists every key; this page is
the commands that write them and an example per backend.

## `meka account` CLI

Add, re-authenticate, list and remove accounts without editing `config.toml` by hand. The
credential prompt / OAuth login runs as part of `add` and `login`, and secrets are written to the
store, never the config file.

| Command | Action |
|---|---|
| `meka account add <name> [--backend B] [--base-url U] [--client-id ID] [--oauth-token-url U] [--interleaved-thinking BOOL] [--prompt-cache-key BOOL] [--stream-usage BOOL] [--max-tool-name-bytes BYTES] [--api-key-stdin \| --token-stdin]` | Add an account. Prompts for the backend and base URL when not flagged, then acquires the secret (OAuth login for `claude-subscription` / `chatgpt-subscription` / `google-ai-subscription`, API-key prompt for `anthropic-messages` / `openai-chat-completions` / `openai-responses` / `gemini-interactions`). On `claude-subscription`, which also signs in with a [long-lived token](../providers/claude-subscription.md#long-lived-token), a terminal is asked which of the two to use. `--api-key-stdin` reads the key from stdin instead, and then needs `--backend` as a flag too, since a prompt would consume the piped key; it is refused for the subscription backends, which have no key to read. `--token-stdin` reads a long-lived token the same way, and is refused on every backend but `claude-subscription`. `--client-id` and `--oauth-token-url` are refused on an API-key backend, which never reads them, and each of `--interleaved-thinking`, `--prompt-cache-key` and `--stream-usage` on every backend but the one that reads it, as `--max-tool-name-bytes` is on the subscription backends. `device_id` has no flag, because Meka resolves and persists it itself. |
| `meka account list` | List configured accounts with backend, base URL, and whether each has a stored credential; `--format json` prints the same as one document. Also names any stored credential that no account claims (see [Leftover credentials](#leftover-credentials)). |
| `meka account login <name> [--api-key-stdin \| --token-stdin]` | Re-acquire the secret for an existing account (re-authenticate, recover from a dead OAuth refresh token, or rotate an API key or a long-lived token). On `claude-subscription` a terminal is asked whether to sign in through the browser or with a long-lived token. `--api-key-stdin` reads the key from stdin for scripted rotation, and is refused on the subscription backends, which have no key to read; `--token-stdin` reads a long-lived token, and is refused on every backend but `claude-subscription`. Every setting on the account is kept. |
| `meka account remove <name>` | Remove the `[accounts.<name>]` entry from the config file, then delete the stored credential from the store. Refused while any profile names the account, naming the profiles: remove or repoint those first. Works on a name with only one of the two halves, so it can clean up after a hand-edit, or after a removal whose credential failed to delete. |
| `meka account rename <name> <new-name>` | Rename the account in place. The `[accounts.<name>]` table keeps its position and comments, every profile naming it follows, and its stored credential moves with it, so no login is needed. Refused when the new name is taken, a leftover credential is stored under it, or another Meka is refreshing the account's token at that moment. Stop running hosts first: a session a host already runs on the account finds no credential under the old name when its token comes due, and is refused that refresh and every turn after it until the host is started again, or `meka serve` reads the file again with `POST /v1/config/reload`. `meka serve` refuses the rename itself while one may. |
| `meka account usage` / `whoami` / `stats` | The read-only account views; see [Account info](./account.md). |

`--api-key-stdin` and `--token-stdin` say the secret is on standard input, for scripted setup:

```console
$ printf '%s' "$OPENAI_API_KEY" | meka account add openai --backend openai-chat-completions --api-key-stdin
```

Piped or redirected, the whole stream is the secret. Where standard input is a terminal, Meka
asks for the secret instead and takes the line you type or paste, which a Unix terminal does not
echo.

There is no `account set`. An account has three settings a user writes, and each is the kind of
thing a login was made against, so a change is an edit to `config.toml` followed by
`meka account login <name>` when the endpoint moved.

A running `meka serve` offers the same verbs over HTTP, on `/v1/accounts` under the `config:w`
scope; see [Managing the installation](./http-api.md#managing-the-installation).

## `meka profile` CLI

Add, switch, edit and remove profiles. A profile holds no secret, so none of these commands runs a
login.

| Command | Action |
|---|---|
| `meka profile add <name> [--account A] [--model M] [...]` | Add a profile. Prompts for the account and model when not flagged (a sole account is offered as the default; the model prompt offers `claude-opus-5-6` on a Claude account, `gpt-6.3-astra` on an OpenAI one, `gemini-4-neon` on `gemini-interactions` and `gemini-4-neon-high` on `google-ai-subscription`), then offers an optional advanced step covering thinking, context window and effort, each where the backend reads it, plus the thinking budget if you answer `budgeted`. Every other [profile field](../configuration/config-file.md#profile-fields) has a flag writing the key of the same name: `--context-window`, `--max-output-tokens`, `--max-request-bytes`, `--effort`, `--vision`, `--deferred-tools`, `--thinking`, `--thinking-budget`, `--cache-control`, `--thinking-display <DISPLAY>`, `--encrypted-reasoning`, `--reasoning-summary` and `--cyber-access-program`; `--fallback <name>`, repeatable, adds to `fallbacks`, and `--parameter <field>=<value>`, repeatable, writes one of the [`parameters`](../configuration/config-file.md#parameters), so one non-interactive command can create a profile of any shape. An unflagged setting is left out of the profile so its documented default applies. Writes `default_profile` only when a second profile joins a sole one, naming the one that was alone. |
| `meka profile list` | List configured profiles with account, backend, model and the default marker; `--format json` prints the same as one document. Names any profile whose account is not configured. |
| `meka profile set <name> <key> <value>` | Change one setting on an existing profile, in place. `--unset` in place of the value removes the key instead. See [Changing one setting](#changing-one-setting). |
| `meka profile use <name>` | Set `default_profile` to this profile. |
| `meka profile remove <name>` | Remove the `[profiles.<name>]` entry from the config file. Refuses the default while two or more profiles would remain, so point `default_profile` elsewhere first with `meka profile use`; with one profile left the key is dropped, since that profile is the default by the rule. Warns if any sessions are pinned to the profile it deleted (those refuse to resume until it is configured again, or moved with `meka -r <id> --profile <name>`). The account and its credential stay. |
| `meka profile rename <name> <new-name>` | Rename the profile in place. The `[profiles.<name>]` table keeps its position and comments, `default_profile` follows when it named the profile, and every session recorded on it moves, sub-agent sessions and their pinned spawn terms included. Refused when the new name is taken, when a root session already records it, or when a sub-agent is pinned to it; a sub-agent that follows its parent runs on the parent's profile whatever its row records, and is not counted. Stop running hosts first, or have `meka serve` read the file again with `POST /v1/config/reload`: a host keeps the names it last read, and its sessions on the renamed profile are refused their next turn until it reads the new one. |

A running `meka serve` offers the same verbs over HTTP, on `/v1/profiles` under the `config:w`
scope, and serves what it wrote without a restart; see
[Managing the installation](./http-api.md#managing-the-installation).

### Changing one setting

`meka profile set <name> <key> <value>` writes one key into `[profiles.<name>]`: every other
setting keeps its value, and every comment you wrote above or beside a key stays attached to that
key. This is how a profile's model changes, since there is no per-run flag for it.

Keys are left in the order [Profile fields](../configuration/config-file.md#profile-fields) documents, so a profile Meka has
written to is in that order whatever order it was in before. That is deliberate rather than
incidental: every writer normalizes, so the file does not depend on which command last touched it,
and there is one shape to read rather than one per history. Comments move with their keys, so an
annotated profile stays annotated.

```console
$ meka profile set work model claude-opus-5-6
$ meka profile set work context_window 200000
$ meka profile set work effort --unset
```

`--unset` removes the key so the profile falls back to Meka's default for it, and an absent key
follows whatever the documented default later becomes. An empty value on a string key (`effort`,
`cyber_access_program`) removes it the same way. `model` is the one key with no default to fall
back to, so `--unset model` and an empty `model` are both refused.

These keys are settable, each named after the [profile field](../configuration/config-file.md#profile-fields) it writes, in the
order the fields are documented:

| Key | Value |
|---|---|
| `model` | Any non-empty string, forwarded to the provider verbatim; the one key `--unset` refuses |
| `fallbacks` | Profile names, comma-separated; `--unset` removes the list |
| `context_window` | A whole number of tokens |
| `max_output_tokens` | A whole number of tokens |
| `max_request_bytes` | A whole number of bytes |
| `effort` | Any string |
| `vision` | `true` or `false` |
| `deferred_tools` | `native`, `append` or `indirect` |
| `thinking` | `adaptive`, `budgeted`, or `off` |
| `thinking_budget` | A whole number of tokens |
| `cache_control` | `true` or `false` |
| `thinking_display` | `updates`, `summarized` or `redacted` |
| `encrypted_reasoning` | `true` or `false` |
| `reasoning_summary` | `true` or `false` |
| `cyber_access_program` | Any string |
| `parameters.<field>` | A TOML literal: `0.6`, `true`, `'"text"'`, `'["a", "b"]'` or `'{ order = ["x"] }'`; a bare word is refused rather than read as a string. One top-level field at a time; `--unset parameters` removes them all |

A token count must be whole and at most 9223372036854775807, the largest integer TOML can represent;
anything else is refused before the file is opened. A boolean takes `true` or `false` and nothing
else, so `yes` and `1` are refused rather than read as true. A key that is not on the list, and a
profile name that is not configured, are both refused by name with the valid ones listed.

`account` is on the profile but deliberately not settable, and the refusal says why rather than
leaving it silently off the list: moving a profile to another account moves every session on it
onto another credential and possibly another backend. Add a profile on the other account instead.
An account key (`base_url`, `client_id`, ...) is refused with a pointer to the account table.

Five more rules are enforced on `meka profile add` and `meka profile set` alike, so neither door
can leave behind a profile the other would have declined:

- **A profile without a model.** A session on such a profile is refused by name at its first turn,
  so `--unset model`, `set <name> model ""` and `add --model ""` are refused before the file is
  written.

- **A key on a backend that never sends it.** `thinking` and `thinking_budget` are Anthropic
  Messages request fields, so profiles on `anthropic-messages` and `claude-subscription` accounts
  carry them and nothing else does.
  [`thinking_display`](../configuration/config-file.md#thinking_display) is narrower still: it shapes a request only
  `claude-subscription` sends, so a profile on an `anthropic-messages` account takes a thinking
  field and declines the display beside it. `set` refuses the key and `add` the flag, before any
  prompt, and neither writes anything: the key never lands where it would read plausibly and do
  nothing. `set --unset` is allowed on all of
  them, because removing an inert key is the remedy rather than the offense, and a hand-edited file
  is the one place one can already be sitting; such a file warns at startup. The account keys
  `client_id` and `oauth_token_url` follow the same rule on `meka account add`, which refuses them
  for an API-key backend. [`parameters`](../configuration/config-file.md#parameters) is the same
  on the subscription backends, which send none, and
  [`effort`](../configuration/config-file.md#effort) on `google-ai-subscription`, where the
  model id carries the tier.
- **A parameter Meka writes itself**, such as `stream` or `max_completion_tokens`. Each field of
  the request has one owner, so the refusal names the profile field that decides it, where one
  does; the config is refused at load the same way.
- **A [`max_output_tokens`](../configuration/config-file.md#max_output_tokens) that does not exceed the thinking budget**, under
  `thinking = "budgeted"` on one of those two backends. The budget is drawn from the output cap, so
  such a profile cannot produce a valid request; both commands check the file they are about to
  write and refuse before writing it.
- **[`deferred_tools = "native"`](../configuration/config-file.md#deferred_tools) on a backend
  with no mechanism of its own to load a tool**, `openai-chat-completions` and
  `google-ai-subscription`, which take `append` and `indirect`; the config is refused at load
  the same way.

### Leftover credentials

Adding an account by hand works: write an `[accounts.<name>]` block, then run `meka account login
<name>` to attach the credential. Deleting one by hand is only half the job. Credentials live in the
store keyed by account name, so removing the block takes the settings away and leaves the API
key or OAuth refresh token behind, still valid.

Nothing deletes it on your behalf. Meka will not sweep the store against the config at startup:
`MEKA_CONFIG_DIR` and `MEKA_DATA_DIR` are independent, so a config read from the wrong place, or one
Meka could not parse, would present as "no accounts configured" against a real store and take
every credential with it. Losing an OAuth refresh token that way means redoing the browser login for
each account.

Instead, `meka account list` reports what it finds:

```console
$ meka account list
Name  Backend             Base URL  Authenticated
work  anthropic-messages  -         yes

Stored credentials with no account: archive
```

`meka account remove archive` then deletes it. The same applies to MCP servers, reported by [`meka
mcp list`](./mcp.md#meka-mcp-cli) and cleaned by `meka mcp remove <name>`.

The one credential to keep is the one [a rename cut short](#a-rename-cut-short) left behind.

### A rename cut short

`meka account rename` and `meka profile rename` write the store first and `config.toml` second, and
take the first back when the second fails. A Meka that dies between the two, killed or with the
machine losing power, takes nothing back: the store carries the new name and the file the old one.
Nothing is lost, and the rename is finished by making the file say what the store does.

- **An account.** `meka account list` shows the old name as not authenticated and the new one
  under "Stored credentials with no account", a run on the account asks for a login, and the same
  rename is refused over the leftover credential. Leave that credential where it is: rename
  `[accounts.<name>]` to `[accounts.<new-name>]` in `config.toml`, and point the `account` of
  every profile on it at the new name. The account is authenticated again without a login.
- **A profile.** `meka session list` shows its sessions on the new name, each is refused its next
  turn as naming no configured profile, and the same rename is refused because sessions already
  record the new name. Rename `[profiles.<name>]` to `[profiles.<new-name>]`, and write the new
  name wherever else the file has the old one: `default_profile`, and another profile's
  `fallbacks`.

A host that was running reads the edit as it reads any other; see
[When edits take effect](../configuration/overview.md#when-edits-take-effect).

## Examples

Each backend needs an account and then a profile on it; the account holds the login, the profile
names the model.

### `claude-subscription`

```console
$ meka account add anthropic --backend claude-subscription
# Prints the OAuth login URL for you to open, then stores the token in the store.
$ meka profile add work --account anthropic --model claude-opus-5-6
```

### `anthropic-messages`

```console
$ meka account add anthropic --backend anthropic-messages
# Prompts for your Anthropic API key (sk-ant-api03-...).
$ meka profile add work --account anthropic --model claude-opus-5-6
```

### `openai-chat-completions`

```console
$ meka account add openai --backend openai-chat-completions
# Prompts for your OpenAI API key (sk-...).
$ meka profile add work --account openai --model gpt-6.3-astra
```

### `openai-responses`

```console
$ meka account add openai --backend openai-responses
# Prompts for your OpenAI API key (sk-...). Same key as openai-chat-completions,
# newer protocol; also reaches Ollama, vLLM, LM Studio and OpenRouter.
$ meka profile add work --account openai --model gpt-6.3-astra
```

### `chatgpt-subscription`

```console
$ meka account add chatgpt --backend chatgpt-subscription
# Prints the ChatGPT OAuth login URL for you to open.
$ meka profile add work --account chatgpt --model gpt-6.3-astra
```

### `gemini-interactions`

```console
$ meka account add gemini --backend gemini-interactions
# Prompts for your Gemini API key.
$ meka profile add work --account gemini --model gemini-4-neon
```

### `google-ai-subscription`

```console
$ meka account add google --backend google-ai-subscription
# Prints the Google sign-in URL for you to open, then takes the code its page shows.
$ meka profile add work --account google --model gemini-4-neon-high
```

Read the warning [its page](../providers/google-ai-subscription.md) opens with first.

### Ollama (local, no key)

```console
$ printf 'unused' | meka account add ollama --backend openai-chat-completions \
    --base-url http://localhost:11434/v1 --api-key-stdin
$ meka profile add local --account ollama --model llama3
```

### OpenRouter

```console
$ meka account add openrouter --backend openai-chat-completions \
    --base-url https://openrouter.ai/api/v1
# Prompts for your OpenRouter key (sk-or-...).
$ meka profile add sonnet --account openrouter --model anthropic/claude-sonnet-5.5
$ meka profile add gpt --account openrouter --model openai/gpt-6.3-astra
```
