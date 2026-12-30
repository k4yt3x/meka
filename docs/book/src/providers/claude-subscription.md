# Claude subscription

The **Anthropic Messages API** billed to a Claude subscription. Authenticates by OAuth and mimics the Claude Code CLI's exact request shape, headers and request signing. Use this instead of a per-token Anthropic API key; for that, see [`anthropic-messages`](./anthropic-messages.md), which speaks the same protocol.

Named for the subscription rather than the protocol because that is what you are choosing: the endpoint is always `api.anthropic.com` and the client shape comes with the billing relationship.

> **Note:** This backend replicates Claude Code's fingerprinting and attestation machinery exactly. Modifying the request body, headers, or OAuth flow will cause requests to be rejected by Anthropic. If you hit 401/403 errors, verify that no middleware is rewriting the request.

## Configuration

| Setting | Value |
|---------|-------|
| Account `backend` | `claude-subscription` |
| Default base URL | `https://api.anthropic.com` |
| Credential | OAuth bundle or [long-lived token](#long-lived-token) kept in the store (acquired via `meka account add` / `login`) |
| Auth method | `Authorization: Bearer <oauth_token>` |
| API version | `2023-06-01` |

### Quickest start

```bash
meka account add anthropic --backend claude-subscription
meka profile add work --account anthropic --model claude-opus-5-6
```

`meka account add` prints an authorization URL for you to open, walks you through authorization,
and saves the tokens to the store under the `[accounts.anthropic]` table it writes.
`meka profile add` then names the model; a sole profile is the default.

### Config file

The two commands write this for you; you can also edit it by hand (secrets stay in the store):

```toml
default_profile = "work"

[accounts.anthropic]
backend = "claude-subscription"
# device_id, oauth_token_url, client_id are all optional overrides

[profiles.work]
account = "anthropic"
model = "claude-opus-5-6"
effort = "xhigh"         # optional; unset sends "medium", Claude Code's default for Opus 5.6
thinking = "adaptive"    # optional; "adaptive"|"budgeted"|"off", default "adaptive"
thinking_display = "summarized"  # optional; summarized|updates|redacted, default summarized
```

See [Configuration → Config file](../configuration/config-file.md) for the full list of fields.

## Backend-specific keys

### `effort`

Sent as `output_config.effort` under the `effort-2025-11-24` beta. When unset, Meka sends `medium`, Claude Code's default for Opus 5.6; only a model that takes no effort at all gets neither the field nor the beta. An explicit value is absolute: sent verbatim, with no validation or clamping, whatever model it is aimed at. Typical values: `"low"`, `"medium"`, `"high"`, `"xhigh"`, `"max"`. See [Reasoning effort](#reasoning-effort).

### `thinking`

`adaptive` (the default) sends `thinking: {"type": "adaptive"}`; `budgeted` sends `{"type": "enabled", "budget_tokens": N}` from the profile's `thinking_budget` (falling back to [`[thinking].budget`](../configuration/config-file.md#thinkingbudget)), which pre-4.6 models require; `off` sends no thinking field. `temperature` follows whether thinking is on at all, not which encoding it uses. The betas do not: they are gated on the model alone.

### `thinking_display`

How the model's thinking is presented, one of Claude Code's three display modes. `summarized`,
the default, sends `thinking.display = "summarized"` and streams a short readable summary, which
is what Claude Code sends with its `showThinkingSummaries` setting on. `updates`, Claude Code's
own default since 2.1.263, sends `thinking.display = "updates"` under the
`thinking-display-updates-2026-08-18` beta: the server streams token estimates instead of the
text, whose running total the screen draws as `Thinking · 1.2k tokens`. `redacted` sends the
`redact-thinking-2026-02-12` beta and no display field, and the server may answer with opaque
`redacted_thinking` blocks. In every mode the `thinking` blocks come back signed, and Meka stores
and replays them verbatim, so multi-turn reasoning continuity is maintained. With thinking off
nothing is displayed and the redaction beta is sent, as Claude Code does.

A stored block records that its signature is Claude's, so resuming the session under an OpenAI profile does not replay a Claude signature as encrypted reasoning. The rule runs the other way as well: a thinking block with no signature, sealed by the Responses API or returned unsigned by an Anthropic-compatible endpoint, is left out of a Claude request, because the protocol requires one. A block returned with an empty signature, as OpenRouter returns one for a model that does not sign, goes back with it; an endpoint that cannot verify it is answered as [a rejected signature](../usage/sessions.md#rewinding-a-session) is, and so is a `redacted_thinking` block it cannot verify, such as one OpenRouter returns for Gemini.

### `device_id`

Stable per-machine identifier embedded in `metadata.user_id` to mirror Claude Code's `~/.claude.json` device id (`getOrCreateUserID` in `utils/config.ts`).

If unset, Meka first tries to adopt `userID` from `~/.claude.json` (so Meka and Claude Code on the same machine present as the same device). If that file is missing or has no `userID`, Meka generates a 64-character hex string. Either way the resolved value is persisted back to `[accounts.<name>].device_id` in `config.toml`. Other backends ignore this field; no stub config file is written for them.

### `client_id`

Optional override for the OAuth client id. Defaults to Claude Code's client id; rarely needed.

## Authentication

### OAuth login

`meka account add` (and `meka account login <name>` to re-authenticate) performs an OAuth 2.0 Authorization Code flow with PKCE:

1. Meka generates a PKCE challenge and prints the URL of Claude's authorization page for you to open.
2. You authorize the application in your browser.
3. You paste the authorization code back into Meka (the redirect URI is the platform.claude.com hosted callback page, not a local listener).
4. Meka exchanges the code for access + refresh tokens.
5. Tokens are kept in the store and refreshed automatically.

The OAuth client id defaults to Claude Code's client id but can be overridden per account via `client_id`.

The URL is the sign-in link Claude Code prints. On Claude Code's client id that is its short link, `https://claude.ai/oauth/authorize?` followed by a two-character number that names the client and the scopes, and then the PKCE challenge. It carries no state, so the state the page shows after the `#` of the code is the server's own, and Meka takes the code whatever state follows it. An account with a `client_id` of its own gets the long link, which names the client, the scopes and the state, and there a code pasted under another login's state is refused. Either way a paste that is not the whole `code#state` (a web address, a verification code from the browser, half of the code) is refused and asked for again, as Claude Code does.

### Token lifecycle

1. Acquire the initial token with `meka account add` / `login`.
2. The token bundle is kept in the store, keyed by the account name.
3. On subsequent launches the token is loaded from the store.
4. Meka refreshes the access token automatically when it's within 5 minutes of expiry; the new token is written back to the store under the same account.
5. If the refresh token dies, run `meka account login <name>` to re-authenticate. Meka says so itself: a refresh the authorization server *rejects* ends the turn with that command in the error, naming the account. A refresh that fails because the token endpoint is rate-limited or down is retried with backoff instead, since neither answer means the grant is bad.

**Token refresh URL:** defaults to `https://platform.claude.com/v1/oauth/token`. Configurable via `oauth_token_url` on the account.

**Refresh scope:** a refresh names its scope as Claude Code's does. On an account that keeps Claude Code's client id it asks for `user:profile`, `user:inference`, `user:sessions:claude_code`, `user:mcp_servers`, `user:file_upload` and `user:plugins`, then those of `user:projects:read`, `user:projects:write` and `user:privacy_consents:write` the token already carries. When the authorization server answers `invalid_scope`, Meka asks once more: for the scopes the token carries, or with no scope when none are recorded, which asks for the grant as it stands. On an account with a `client_id` of its own a refresh asks for the scopes the token carries, and names none until they are recorded. The scopes a token carries are what the server stated when it issued the token, at the login or the last refresh, and are kept with it in the store.

### Long-lived token

A browser login has an end date that refreshing does not move, about a month after it is made as Anthropic issues them now. Anthropic also mints a token that lasts a year, which Claude Code prints with `claude setup-token`, and an account takes one in place of a login:

```console
$ claude setup-token
$ meka account login anthropic --token-stdin
Enter your long-lived token:
```

At a terminal `meka account add` and `meka account login` ask which of the two to sign in with, so the flag is for a script that pipes the token in. Over HTTP it is the `token` of `POST /v1/accounts` and of `POST /v1/accounts/{name}/login`. Meka does not read `CLAUDE_CODE_OAUTH_TOKEN`: an account's credential is in the store, whichever way it was signed in.

The token carries the `user:inference` scope alone. It runs turns exactly as a login does, and Anthropic rejects the account reads made with it: `meka account usage`, `meka account stats` and the screen's `/usage` fail with Anthropic's 403, and `meka account whoami` shows no identity.

Nothing refreshes the token, and Meka is not told when it ends. When it lapses or you revoke it in your Claude account's settings, the turn fails with Anthropic's own reason and `meka account login <name>`, which takes the next token or a browser login. Each later request presents the token again, so one Anthropic rejected by mistake is not given up on.

## Supported models

Any model your Claude Code subscription exposes. For the current line-up and their retirement dates, see [Anthropic's models overview](https://docs.claude.com/en/docs/about-claude/models/overview); `meka profile add` suggests `claude-opus-5-6` for a profile on a Claude account.

Meka forwards the model string verbatim and doesn't gate which strings are valid. What is model-derived is a small set of gates, each pointed the way Claude Code points it. `temperature` is an allowlist, so an unrecognized model omits the field rather than earning a 400: it goes only to the models that still accept sampling params (Opus 4.6, Sonnet 4.6, Haiku 4.5, and older). `mid-conversation-tool-changes-2026-07-01` and `output_config.effort` are denylists, so an unrecognized model gets both: withholding the first would silently drop the tool changes Meka relies on, and effort is what a newer model is for. The `claude-code-20250219` beta is skipped for the Haiku tier. See [Beta header](#beta-header) and [Reasoning effort](#reasoning-effort).

## API details

**Endpoint:** `POST {base_url}/v1/messages?beta=true`

**Authentication & identity headers:**

- `Authorization: Bearer <oauth_token>`
- `anthropic-version: 2023-06-01`
- `anthropic-beta: <comma-separated beta list>` (computed per request, see below)
- `x-app: cli`
- `User-Agent: claude-cli/<version> (external, cli)`
- `X-Claude-Code-Session-Id: <uuid>`: the session's id, and on a sub-agent's request the id of the session at the root of its family, so a conversation and its sub-agents are one session to the endpoint
- Stainless SDK identification headers (`x-stainless-*`)
- `x-claude-code-request-class`: `main` for a turn of the conversation, `subagent` for a sub-agent's turn (with `x-claude-code-agent-type: general-purpose`, the built-in agent an `Agent` call without a custom definition runs), `compaction` for a compaction's requests
- `x-claude-1p-request-class`: the same request under Claude Code's first-party name for its class: `main` for a turn of the conversation and for every compaction's requests, `blocking-subagent` for a sub-agent's turn
- `x-claude-code-agent-id`: on every request a sub-agent makes, its compaction's included, an id in Claude Code's sub-agent shape (`a` and sixteen hex digits) derived from the sub-agent's session; `x-claude-code-parent-agent-id` on a nested sub-agent's, naming the sub-agent that spawned it
- `x-claude-code-prompt-id`: the same id the billing header's `cc_prompt_id` carries, on every request that has one, which a compaction's do not
- `x-claude-code-prev-tool-durations`: on the request after a tool round, `name=milliseconds` per call the round ran, `;`-separated, in dispatch order
- `x-cc-compaction-request` and `x-claude-code-compaction`: on a compaction's requests, what set it going: `manual` for `/compact`, `POST /compact` and `context_compact`, `auto` for a ceiling crossed, `reactive` for a request the provider rejected as too large
- `x-cc-context-compacted` and `x-claude-code-context-compacted`: the same word on the conversation's first request after a compaction
- `x-claude-code-sandy-plover`: on every request, the tools the session and its sub-agents have called, each once and first call first (a call counts once it reaches its tool, refused or not; a name no tool answers to never does, nor a tool this backend does not carry), as a JSON array of `{"name": …}` with `"mcp": true` on an MCP server's tool; `[]` before the first call. The list survives a compaction and a resume. A name outside `A-Z`, `a-z`, `0-9` and `_.:-`, or longer than 256 bytes, is listed as `unreadable-tools-used-before-summary`. Past 64 entries or 7168 bytes the list opens on that name and carries as many of the rest as fit

These are what Claude Code 2.1.357 says about each request; for the two compaction facts it keeps a first-party name and a gateway-hint name and sends both.

### Account and token requests

The requests outside a conversation are the ones Claude Code 2.1.357 makes through its HTTP library rather than its API client, and Meka words them the same way. Each carries `Accept: application/json, text/plain, */*` and `Accept-Encoding: gzip, deflate, br`, none of the headers above, and:

| Request | Made by | Also carries |
|---|---|---|
| `POST {oauth_token_url}` | a login's code exchange, a refresh | `Content-Type: application/json`, `User-Agent: axios/1.15.2` |
| `GET /api/oauth/usage` | `meka account usage`, `/usage` | `Content-Type: application/json`, `User-Agent: claude-cli/<version> (external, cli)`, `Authorization`, `anthropic-beta: oauth-2025-04-20` |
| `GET /api/oauth/profile` | `meka account whoami` | `Content-Type: application/json`, `User-Agent: claude-code/<version>`, `Authorization`, `Cache-Control: no-cache` |
| `GET /api/oauth/claude_cli/roles` | `meka account whoami` | `User-Agent: claude-code/<version>`, `Authorization` |
| `GET /api/organization/claude_code_first_token_date` | `meka account stats` | `User-Agent: claude-cli/<version> (external, cli)`, `Authorization`, `anthropic-beta: oauth-2025-04-20` |

The body of a token request lists its members in Claude Code's order: `grant_type`, `code`, `redirect_uri`, `client_id`, `code_verifier`, `state` for a code exchange, and `grant_type`, `refresh_token`, `client_id`, `scope` for a refresh. One header differs from the client's: its `Accept-Encoding` also names `compress`, which Meka does not decode and so does not offer.

### Beta header

Composed dynamically from the model, window and thinking settings, mirroring Claude Code's own assembly. Order is significant; the list below matches the Claude Code 2.1.357 interactive-CLI wire capture on Opus 5.6 (tools present, thinking on, display summarized) exactly; the `updates` display adds its beta, captured on 2.1.301:

| Beta | When |
|------|------|
| `claude-code-20250219` | All models *except* Haiku family |
| `oauth-2025-04-20` | Always (subscription auth) |
| `context-1m-2025-08-07` | The profile's `context_window` is a million tokens or more; Claude Code sends it for the `[1m]` model variant its user selected |
| `interleaved-thinking-2025-05-14` | Any modern Claude (4.x+) |
| `redact-thinking-2026-02-12` | Any modern Claude under `thinking_display = "redacted"`, or with thinking off unless the display is `summarized` |
| `context-management-2025-06-27` | Any modern Claude (4.x+) |
| `prompt-caching-scope-2026-01-05` | Always |
| `per-turn-control-2026-07-01` | Opus 5.5 and 5.6, Sonnet 5.5 and 5.6, Haiku 5.5, Fable 5.1, Fable 5.2 and Mythos 5.2, the eight models Claude Code sends per-turn effort for; nothing newer, since Claude Code sends nothing for a model its catalog does not list |
| `mid-conversation-tool-changes-2026-07-01` | Everything except Claude 3.x, Opus 4.7 and older, Sonnet 5 and older, and Haiku 4.5, which is where Claude Code's catalog withholds `mid_conv_tool_change` |
| `tool-provenance-2026-10-26` | Always. Its body half, `ownership_metadata` on an MCP server Claude Code connects to on the user's behalf, never applies: every MCP server Meka knows is one you configured |
| `thinking-token-count-2026-05-13` | Any modern Claude (4.x+) |
| `advanced-tool-use-2025-11-20` | When the request carries tools (Meka always does) |
| `effort-2025-11-24` | Every model that takes an effort at all, whether or not the profile set one |
| `fallback-credit-2026-06-01` | A compaction's requests only. Claude Code 2.1.334 arms it on a turn only while its UI shows a fallback model, which the capture never did, and on a compaction whenever the model has a refusal fallback in its catalog; it only advertises that the server may answer with a fallback credit, and Meka sends no `fallbacks` of its own |
| `thinking-binding-controls-2026-08-01` | Any modern Claude with thinking on. Nothing in the body goes with it: Claude Code leaves the binding behavior to the server |
| `thinking-display-updates-2026-08-18` | Any modern Claude with thinking on under `thinking_display = "updates"`, paired with `thinking.display = "updates"` |
| `extended-cache-ttl-2025-04-11` | Every request but a compaction's and a sub-agent's, which take the API's own TTL; see [Cache control](#cache-control) |
| `cache-diagnosis-2026-04-07` | Always, paired with the body's `diagnostics.previous_message_id`: the id of the previous response's message, on a compaction's requests too, or `null` on a conversation's first request and after a resume |

### System prompt

Sent as an array of three `text` blocks:

1. `x-anthropic-billing-header: cc_version=<version>.<fingerprint>; cc_entrypoint=cli; cch=<xxHash64-attestation>;` plus, when they apply, ` cc_is_subagent=true;`, ` cc_prev_req=<request id>;`, ` cc_prompt_id=<uuid>;`, ` cc_turn_origin=<origin>;`, ` cc_prompt_index=<n>; cc_turn_index=<n>;`, ` cc_prev_msg=<message id>;` and ` cc_prev_prompt_index=<n>; cc_prev_turn_index=<n>;`, in that order. The fingerprint suffix is a 3-character hex hash derived from the first user message (`SHA256(salt + msg[4] + msg[7] + msg[20] + version)[:3]`); the `cch` token is xxHash64 of a filtered copy of the serialized request body, computed and patched in just before send.

   `cc_prompt_id` identifies one prompt and stays the same across every request that prompt produces, including the whole tool loop; a sub-agent inherits its spawner's. `cc_turn_origin` says where that prompt came from: `human` for words a person typed through any host, `scheduled` for a turn opened on schedules' fires alone, `peer` for one opened on inbox items that include a message, `task_notification` for finished background work delivering itself. `cc_turn_index` is the turn's 1-based ordinal in its session and `cc_prompt_index` counts the turns a person opened up to and including it; the pair is stamped when a turn opens and survives a resume, a fork and a compaction. A session that already had turns before Meka numbered them sends no pair at all, as Claude Code does for a transcript it did not number. `cc_prev_req` names the `request-id` of the previous response in the same conversation, so it is absent on a conversation's first request and after a compaction that summarized that response away; a compaction's own requests name it too and are never named by the turn after them. A sub-agent's requests carry `cc_is_subagent`, `cc_prev_req` and the prompt id, and neither the origin nor the position, which is what Claude Code's own sub-agent sends; a compaction's carry `cc_prev_req` and none of the others, which is what its compaction sends. `cc_prev_msg` and its position pair name the response the conversation last received before a compaction, its message id and where its turn stood; every turn's request after the compaction carries them until a response to one of them opens, a retry of a request whose response never opened included, and a second compaction before then names the same response. The response before a compaction is the last answered with a success status, with the message id its message opened under, if it opened.
2. `You are Claude Code, Anthropic's official CLI for Claude.` (fixed identity prefix). A sub-agent's request opens with `You are a Claude agent, built on Anthropic's Claude Agent SDK.` instead, the line Claude Code's own sub-agents carry, and that block is a breakpoint of its own: `cache_control: {type: "ephemeral"}`.
3. One sentence naming block 2 for what it is (a requirement of this API that does not describe the session), then Meka's system prompt. The block carries `cache_control: {type: "ephemeral", ttl: "1h", scope: "global"}`; on a sub-agent's request `{type: "ephemeral"}` alone.

Only block 3 is marked for caching on a turn of the conversation, matching the captured Claude Code CLI wire; `scope: "global"` shares the cached prefix across sessions. Tools carry no `cache_control` (the rolling last-message breakpoint caches the tools+system prefix).

### Body key order

Keys are serialized in Claude Code's own order, which HTTP preserves:

```
model, messages, system, tools, metadata, max_tokens, thinking,
[temperature], [context_management], [output_config], [diagnostics], stream
```

Nothing in Meka depends on that order. `patch_request_body` finds the `cch=00000` placeholder by walking the JSON structurally to the *top-level* `system` key rather than by searching for the billing header, so a conversation that quotes one (which any session about this code does) cannot capture the attestation.

### Other body fields

- `metadata.user_id`: JSON-encoded `{"device_id": "...", "account_uuid": "...", "session_id": "...", "cc_entrypoint": "cli"}` (`device_id` from the account's `device_id`; `account_uuid` from the OAuth token, empty until one is known; `session_id` is the id the `X-Claude-Code-Session-Id` header carries; `cc_entrypoint` is what Claude Code's terminal client names itself, which a signed-in 2.1.357 adds to every request).
- `context_management.edits = [{type: "clear_thinking_20251015", keep: "all"}]`: present when thinking is enabled on a context-management-capable model. Mirrors Claude Code's `apiMicrocompact`.
- `output_config.effort`: see [Reasoning effort](#reasoning-effort).
- `thinking.display`: see [`thinking_display`](#thinking_display); absent with thinking off and under `redacted`.
- `diagnostics.previous_message_id`: the id of the previous response's message in this conversation, `null` on the first request, after a resume, and after a compaction that summarized that response away. A compaction's own requests name it too, and what answers them is not the conversation's previous response. Pairs with the `cache-diagnosis-2026-04-07` beta.
- `temperature: 1` (only when `thinking = "off"`, and only for models that still accept sampling params).
- `tools`: never Meka's MCP meta-tools (`mcp_resource_*`, `mcp_prompt_*`). The endpoint answers a request declaring a tool named `mcp_<x>` with "You're out of extra usage" whatever the tool is, while a server's `mcp__<server>__<tool>` names pass, so a session on this backend neither carries nor lists them.
- Nothing from a profile's [`parameters`](../configuration/config-file.md#parameters): the body is Claude Code's, and a table on such a profile is reported at startup and refused by `meka profile add` and `set`.
- `max_tokens`: `128_000` under `thinking = "adaptive"`, `max(thinking_budget * 2, 32_000)` under `budgeted`, `32_000` under `off`. Claude Code reads the figure off a per-model catalog, which says `128_000` for the 5.5 line, Fable 5.2 and Mythos 5.2 and `64_000` for the rest of the current line-up, and it sends `128_000` for Opus 5.6 and Sonnet 5.6; [`max_output_tokens`](../configuration/config-file.md#max_output_tokens) on the profile states another.

### Reasoning effort

Claude Code never leaves `output_config.effort` to the server on a model that takes one: it looks the model up in a table bundled in its binary, reads that model's `default_effort`, clamps it to what the model supports, and sends the result. Meka also always sends a value, but one value rather than a per-model one, and sends the `effort-2025-11-24` beta alongside it.

| | sent |
|---|---|
| profile sets `effort` | that value, verbatim |
| profile sets nothing | `medium` |
| model takes no effort | nothing, and no beta; a configured value is dropped with a warning |

One value for every model, not a copy of that table. `medium` is what Claude Code 2.1.357 sends for Opus 5.6, the model `meka profile add` suggests, and for Sonnet 5.6, and what the 2.1.334 table says for the 5.5 line, Fable 5.2 and Mythos 5.2; Opus 4.7 says `xhigh`, the other entries say `high`, and `high` is what Claude Code falls back to for any model the table gives none. Carrying the per-model figures instead would add facts about Anthropic's data that go stale on their release schedule and buy nothing, because the server cannot tell a default Meka chose from a value you configured. Models that take no effort at all are the Claude 3.x line, Opus 4.0/4.1, Sonnet 4.0/4.5 and Haiku 4.5.

A value you configure is absolute. Claude Code silently lowers `xhigh` or `max` to `high` on a model whose bundled entry lacks the capability; Meka does not, because that table is a snapshot of someone else's system and quietly overriding what you asked for on the strength of it is worse than letting the API answer.

Only `claude-subscription` does this. `anthropic-messages` still omits `effort` when the profile sets none, because it can point at any Anthropic-compatible endpoint and has no standing to assert a default there.

### Cache control

The most recent message's last content block and the user system prompt carry `cache_control: {type: "ephemeral", ttl: "1h"}`. The 1h TTL is what an OAuth subscriber's Claude Code turn carries on the wire. A compaction's requests carry the breakpoints without the TTL and without the `extended-cache-ttl-2025-04-11` beta, as Claude Code's do: the summary is read once, and an hour of cache would be paid for and never read back. A sub-agent's requests carry them the same way, and without `scope: "global"`, which is the sub-agent wire Claude Code 2.1.284 sends.

Caching is prefix-based: the tools array precedes the system prompt, which precedes the messages, so a byte changing early invalidates everything after it. Meka is built so that nothing which changes mid-session sits in that prefix.

- **The system prompt is fixed for a session.** It carries only the role description, permission model, standing instructions, guidelines, and OS/shell info, all resolved once at startup. The tool catalog, skill list, and MCP server instructions live in the per-turn `<context>` block instead, because all three can change while a session runs.
- **The tools array does not change.** Under the backend's default [`deferred_tools = "native"`](../configuration/config-file.md#deferred_tools) every deferred tool is declared from the first request with `defer_loading`, and a `tool_load` answers with a reference the API expands in place rather than adding to the array. Under `append` the array grows at the tail instead, and the request after a load rewrites the whole cache once; under `indirect` it does not change either, the schema being text the load answered with.
- **Permission toggles cost nothing.** See [Permissions](../usage/permissions.md).

Three things do legitimately invalidate it, all by necessity rather than oversight: compaction, which rewrites the head of the conversation; a `tool_load` call on an `append` profile, which grows the tools array; and an MCP server whose tools change (after `tools/list_changed` or a reconnect), which rewrites the array from the first tool that changed. A listing that changes nothing invalidates nothing. A change to the array re-caches everything behind it once, the system prompt included, and the following request reads it all back.

You can see the effect directly: `/status` reports the cache hit ratio, and reads should dominate from the second turn onward.

### Streaming

Server-Sent Events with the same event taxonomy as [`anthropic-messages`](./anthropic-messages.md): `content_block_start`, `content_block_delta`, `content_block_stop`, `message_delta`, `message_stop`. Every request streams, as the captured CLI wire does; `--no-stream` and the compaction's own calls fold the stream in place. Reasoning streams as `thinking_delta` events; redacted thinking arrives as a `redacted_thinking` block carrying an opaque `data` payload and no signature, rendered as `[redacted thinking]`.
