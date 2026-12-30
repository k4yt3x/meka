# MCP

The [Model Context Protocol](https://modelcontextprotocol.io) is how Meka reaches tools, resources
and prompts it does not implement itself. A server is a process Meka spawns or an HTTP endpoint it
connects to; what it advertises is registered alongside the built-in tools and called the same way.

This page covers running servers: the command suite, where their secrets live, what happens on the
wire, and what the agent can reach. The keys themselves are in the
[config file reference](../configuration/config-file.md#mcp), which is also where tool permissions
are resolved.

## `meka mcp` CLI

A running `meka serve` offers the same verbs over HTTP, on `/v1/mcp` under the `config:w` scope,
and a server added, changed or removed there joins, restarts on or leaves the running manager
without a restart; see
[Managing the installation](http-api.md#managing-the-installation).

Manage configured servers without editing `config.toml` by hand:

| Command | Action |
|---|---|
| `meka mcp list [--format json]` | Print all configured servers, plus any stored OAuth credential that no server claims (see [Leftover credentials](./accounts-and-profiles.md#leftover-credentials)). Under `json`, `{"servers": [...]}` with each server's `name`, `transport`, `required`, `disabled`, and its `permission`, `command`, `args` or `url` where set. |
| `meka mcp get <name> [--format json]` | Print full details for one server: the listing's fields, `deferral`, `inherited` (which of `required` and `deferral` the entry leaves to `[mcp]`), `env_keys`, `header_keys`, the kinds of `credentials` stored and presented to its `url` (never their values), `credentials_for_another_endpoint` (each kind stored for another endpoint, with the origin it was stored for), and every other key as written: `headers_helper`, the `auth` block, `allowed_tools`, `disabled_tools`, `eager_load_tools`, `trust_read_only_hint` and `tool_permissions`. |
| `meka mcp add <name> <url-or-command> [args...] [flags]` | Persist a server. Transport is auto-detected: a URL starting with `http[s]://` means HTTP, anything else means stdio. Preserves existing formatting/comments via `toml_edit`. |
| `meka mcp remove <name>` | Clear stored credentials, delete the server entry and drop any resource-update ledger entries, then revoke the stored OAuth tokens (RFC 7009) at the provider, best-effort. A name with stored credentials but no config entry is cleaned rather than refused. |
| `meka mcp disable <name>` | Set `disabled = true` on the server entry. The next `meka` start skips it entirely. |
| `meka mcp enable <name>` | Clear the `disabled` flag, so the server connects on the next start. |
| `meka mcp reconnect <name>` | Smoke-test a connect; exits non-zero with the error when it fails. |
| `meka mcp tools <name> [--format json]` | Connect and list every advertised tool with its resolved permission, the chain step that decided it, and whether the current config allows it. Useful for populating `--allow-tool`, `--disable-tool`, or `--tool-permission` overrides without leaving the CLI. Under `json`, the object `GET /v1/mcp/{name}/tools` answers with (`server`, `tools[]` of `raw_name`, `description`, `required_permission`, `permission_source`, `allowed`, `loading`) plus `read_only_hint_declined`. |
| `meka mcp login <name>` | Log in to a server. At a terminal you are asked whether to log in with OAuth or a bearer token, and the one you choose [replaces](#credentials) what the server had of the other. A `client_credentials` or `client_credentials_jwt` block is not asked about, and its flow runs. A disabled server with no `[auth]` block is asked for a bearer token only. Where stdin is not a terminal nothing is asked, and the `[auth]` block's flow runs, OAuth for an HTTP server with no block. OAuth on a server with no block assumes `type = "oauth"` and persists the block on success. With `--auth-token-stdin` or `--client-secret-stdin`, stores that secret and exits instead, which is also how you rotate one. A pasted callback the flow cannot read, or one carrying another login's state, is refused and asked for again. |
| `meka mcp logout <name>` | Clear every stored credential for the server, then call the provider's `revocation_endpoint` (RFC 7009) for the OAuth tokens it held, best-effort. |

### Credentials

An MCP server's bearer token, OAuth client secret and OAuth token bundle are kept in the store (`mcp_credentials`, keyed by server name and kind, each bound to the endpoint it was stored for), never in `config.toml`. This is the same rule accounts follow, and for the same reason: `config.toml` is a plaintext file people commit, sync and share.

Each is read from stdin so it never reaches `ps` output or your shell history. One command reads one secret, so `--auth-token-stdin` and `--client-secret-stdin` cannot be combined:

```console
$ pass show notion-token | meka mcp add notion https://mcp.notion.com/mcp --auth-token-stdin
$ pass show acme-secret | meka mcp login acme --client-secret-stdin
```

Piped or redirected, the whole stream is the secret. Where stdin is a terminal, Meka asks for the secret instead and takes the line you type or paste, which a Unix terminal does not echo:

```console
$ meka mcp login notion --auth-token-stdin
Enter your bearer token:
```

At a terminal a bearer token needs no flag. `meka mcp login <name>` asks whether to log in with OAuth or a bearer token, and `meka mcp add` asks the same of a server that wants authorization without saying how (see [the probe](#example-notion)):

```console
$ meka mcp login api
Log in with:
  1. OAuth
  2. Bearer token
> 2
Enter your bearer token:
```

The question is the same however the server is logged in to now. Choosing the way it already logs in renews the credential: a bearer token is asked for and replaces the stored one, and OAuth runs the flow again. Choosing the other replaces what the server has, once the new credential is in hand:

- **OAuth over a bearer token** runs the flow, then stores its tokens, writes `[auth] type = "oauth"` and clears the bearer. A login that fails on the way leaves the bearer as it was. A bearer stored beside an `[auth]` block, which no connect presents, is cleared by an OAuth login the same way.
- **A bearer token over OAuth** asks for the token, then stores it and drops the entry's `[auth]` block with its `client_id`, `scopes` and `redirect_port`, the client secret, and the OAuth tokens, which are revoked.

A `client_credentials` or `client_credentials_jwt` block is not asked about: `login` runs its flow. A disabled server is not asked either, since no flow connects it: at a terminal one with no `[auth]` block is asked for a bearer token, and any other login of it is refused until it is enabled. A flag still stores a secret for it.

From the command line, only that question changes how a server logs in. A secret the server cannot present, such as `--auth-token-stdin` for a server with an `[auth]` block, is refused before it is asked for or read, and with no terminal `meka mcp login <name>` runs the server's flow, refused while a bearer is stored for it.

A confidential OAuth client holds two at once: the long-lived client secret it authenticates with, and the refreshable bundle it obtained. Store the secret first, then run `meka mcp login <name>` to complete the flow. Refreshing the bundle leaves the client secret alone.

A credential is used only for the server it was given for: the OAuth tokens a login obtained are presented to the exact `url` they were issued for, which is their audience, a bearer anywhere on the scheme, host and port of the `url` it was stored with, and a client secret only while the server's `url` is on the scheme, host and port it was stored with. A client secret is never sent to the MCP endpoint itself. It goes to a token endpoint: the one of the authorization server the MCP server's own metadata names, which is usually another host, or `/token` on the `url`'s own scheme, host and port when the server publishes no metadata. When a login's tokens are revoked it also goes to the revocation endpoint of the issuer that login recorded. A `url` moved to another host takes nothing along, so a credential is never used for a server it was not meant for. The server then fails to connect, saying what it holds and for where, until a login, or the secret stored again, gives it one for the new `url`; a bearer beside an `[auth]` block, or a client secret beside a `client_credentials_jwt` block, is never sent and never stops a connect. A credential is bound to the `url` as this process's environment expands it, so a `${VAR}` in the `url` that the environment leaves unset refuses storing a secret for it. `meka mcp get <name>` lists which kinds a server has, without printing any of them, and names under `not presented` each kind it holds for another endpoint with the origin it was stored for. `meka mcp list` names servers that have a stored credential but no `[[mcp.servers]]` entry, which is what a hand-edited config strands.

### `meka mcp add` flags

| Flag | Purpose |
|------|---------|
| `--transport <TRANSPORT>` | Force the transport, `stdio` or `http`; auto-detected otherwise. |
| `--env <KEY=VALUE>` | Environment variable for stdio (repeatable). |
| `--header <KEY=VALUE>` | HTTP header (repeatable). |
| `--auth <AUTH>` | Configure the `[auth]` block: `oauth`, `client_credentials` or `client_credentials_jwt`. |
| `--auth-token-stdin` | Read a static bearer token from stdin and store it. Mutually exclusive with `--auth`. |
| `--client-secret-stdin` | Read an OAuth client secret from stdin and store it. Required by `--auth client_credentials`. |
| `--client-id <CLIENT_ID>` | OAuth or client_credentials client id. Not a secret, so it goes in `config.toml`. |
| `--signing-key <SIGNING_KEY>`, `--signing-algorithm <SIGNING_ALGORITHM>` | JWT signing key path and algorithm (`RS256`, `RS384`, `RS512`, `ES256`, `ES384`), `client_credentials_jwt` only. |
| `--scope <SCOPE>` | OAuth scope (repeatable). |
| `--redirect-port <REDIRECT_PORT>` | Fixed OAuth redirect port (default: ephemeral). |
| `--permission <LEVEL>` | Per-server permission cap, applied to every tool on the server: `none`, `read`, `workspace` or `unrestricted`. Omitted, the level resolves as for any server without the key. |
| `--allow-tool <TOOL>` | Raw tool name to allow (repeatable). When set, only listed tools register. |
| `--disable-tool <TOOL>` | Raw tool name to block (repeatable). Applied after `--allow-tool`. |
| `--eager-load-tool <TOOL>` | Raw tool name to eager-load (repeatable). Listed tools skip the `tool_load` round-trip and ship in the cacheable tools-array prefix from turn 1. |
| `--deferral <MODE>` | Persist `deferral`: `deferred`, `eager` or `hidden`. Omitted, the server inherits `[mcp].deferral`. |
| `--tool-permission <TOOL=LEVEL>` | Per-tool permission override (repeatable). `LEVEL` is `none`, `read`, `workspace` or `unrestricted`. |
| `--no-login` | Skip the login an HTTP server's probe would otherwise start, and the question about it; run `meka mcp login <name>` later. |
| `--required` | Persist `required = true`, so a turn is refused while this server is not connected. Omitted, the server inherits `[mcp].default_required` and is optional by default. |
| `--disabled` | Persist `disabled = true`, so the server is skipped entirely at startup, and run no login for it. Re-enable with `meka mcp enable <name>`. |

### Example: Notion

These signposts are `info` logs, so they need `-v`; at the default `warn` level the command
succeeds silently and the exit code carries the result. Timestamps and targets are elided here.

```console
$ meka -v mcp add notion https://mcp.notion.com/mcp
probe: 'notion' requires OAuth
added 'notion' to ~/.config/meka/config.toml
running OAuth authorization for 'notion' (use --no-login to skip)
no [auth] block for 'notion'; assuming OAuth authorization_code
…
authorized 'notion'
```

`meka mcp add` on an HTTP endpoint:

1. **Probe**: issues an unauthenticated `GET` (3 s timeout, redirects off) and classifies the response per the MCP authorization spec + RFC 6750 + RFC 9728:

   - `2xx` → server is open, no login needed.
   - `401` / `403` with `WWW-Authenticate: Bearer …` → authorization required. A challenge that carries the `resource_metadata="…"` attribute (RFC 9728) states that the server takes OAuth; the attribute is captured at DEBUG.
   - Any other status → couldn't infer, prints the status code.
   - Network failure → prints the error.

2. **Question**: if the probe says authorization is required and nothing says how (no `--auth`, and a challenge with no `resource_metadata`), a person at a terminal is asked whether to log in with OAuth or a bearer token, and a bearer token is asked for and stored with the entry. Where stdin is not a terminal nothing is asked and OAuth is assumed.

3. **Write**: the entry is written to `config.toml` only now, so a refusal or Ctrl-C up to here leaves nothing behind.

4. **Auto-login**: if the probe says authorization is required and no bearer token was given (or `--auth oauth` was explicitly set), the OAuth authorization_code flow runs immediately as though the user had chained `meka mcp login <name>` themselves. The synthesized `[auth] = oauth` block is written back to `config.toml` on success.

5. **Rollback on failure**: if the OAuth flow errors out or is interrupted, the entry just written is purged from `config.toml` (alongside any partial credentials), leaving the user's config clean. The command exits non-zero.

6. **`--no-login`**: skips steps 2 and 4. The entry is still persisted and the probe's hint is still printed; run `meka mcp login <name>` when ready. Useful for scripted setup or when you expect to edit `[auth]` by hand. `--disabled` skips them too, since no login connects a disabled server.

The probe and the auto-login only run for an HTTP server that was not given its bearer token with `--auth-token-stdin`; under `--auth client_credentials` or `client_credentials_jwt` the login is that block's own flow. Stdio servers skip both.

The authorization URL comes from the server's own metadata, and a login whose URL is not an `http` or `https` URL is refused before it is shown anywhere.

Only `meka mcp login` runs the browser flow. A host that connects a server and finds no stored credential (the screen at startup, `meka serve`, `meka acp`, `/mcp reconnect`) marks it failed for want of OAuth credentials for its URL, which each surface words with its own login: `meka mcp login <name>` in a shell, `/mcp login <name>` on the screen, `POST /v1/mcp/{name}/login` over HTTP, rather than printing a URL to a terminal nobody may be watching.

### Remote hosts / SSH sessions

The OAuth flow redirects the browser to `http://127.0.0.1:<port>/callback`. When Meka is running on a different host than the browser (SSH session, container, Codespace, WSL), the browser can't reach back and shows a "connection refused" error page. Meka handles this automatically:

- While `meka mcp login <name>` waits for the callback it also watches stdin.
- The browser's address bar still contains the full callback URL (including `code` and `state`) even when the connection fails. Copy it, paste it into the Meka prompt, and press Enter.
- Whichever completes first, the TCP callback or the pasted URL, wins.

Meka prints the URL exactly once and leaves opening it to you, so the flow is the same on a desktop
and over SSH. The `authorized` line is an `info` log, shown here with `-v`.

```console
$ meka -v mcp login notion
To authorize, open this URL in your browser:

https://mcp.notion.com/authorize?response_type=code&…

Waiting up to 120s for the callback, or paste the callback URL here and press Enter:
http://127.0.0.1:46437/callback?code=…&state=…     ← paste here
authorized 'notion'
```

### Slash command parity

On the screen:
- `/mcp list` (or a bare `/mcp`): a picker of the configured servers with their state; Enter offers reconnect, login and logout for the picked one.
- `/mcp reconnect <server>`: replace the session's connection to the server with a new one, which runs its `headers_helper` again; a new one that cannot be opened leaves the old one serving.
- `/mcp login <server>` / `/mcp logout <server>`: run the auth flow or revoke. Either ends by
  reading `config.toml` whole and serving it to the screen, as a write over HTTP does: the server
  restarts on the credential, or without it, and an account, a profile or a server edited in a
  shell since the screen opened is served with it. A file the screen could not start on refuses
  both until it is repaired. On the screen the URL and the paste field above are one question in
  the composer's place; Esc on it ends the login, and a paste the flow cannot read, or one carrying
  another login's state, is refused and asked again.
- `/mcp <server>:<prompt> [args...]`: render a server-defined prompt as the next user turn.

## Resources and prompts

In addition to tools, Meka exposes MCP resources and prompts through several builtin tools (deferred: the agent finds them under `[Tool discovery]` or with `tool_search`, calls `tool_load` for the schema, then invokes them; absent on a `claude-subscription` profile, whose endpoint rejects tool names starting with `mcp_`; they follow [`[mcp].deferral`](../configuration/config-file.md#mcp-top-level-table), so `eager` declares them from the first request and `hidden` leaves them out):

| Builtin | Purpose |
|---------|---------|
| `mcp_resource_list` | List resources from one or every configured server. |
| `mcp_resource_read` | Read a resource by `server` + `uri`; text inline, binary base64-encoded. |
| `mcp_prompt_list` | List prompts from one or every configured server, including their declared arguments. |
| `mcp_prompt_get` | Render a prompt by `server` + `name` with optional `arguments`; returns `<role>: <text>` lines. |
| `mcp_resource_subscribe` | Subscribe the session to `resources/updated` notifications for a specific URI. Refused when the server will not watch it; otherwise the subscription outlives a reconnect, a restart of the server and the session's release, and lasts until the session unsubscribes or is deleted or the server is removed; a session another Meka process deletes is let go here within the hour. The server is asked only for a URI no session holds yet. A sub-agent is a session of its own. |
| `mcp_resource_unsubscribe` | Cancel the session's own subscription. The server is asked to stop only once no session holds one to the URI; a session that holds none is refused. |
| `mcp_resource_updates_list` | List the latest recorded update per resource in the shared, bounded MCP context log; it resets when the host restarts. |

## Startup concurrency

MCP servers connect in parallel at startup, partitioned by transport so a fleet of stdio servers (process-spawn bound) doesn't fight a fleet of HTTP servers (network bound):

- stdio: [`[mcp].stdio_concurrency`](../configuration/config-file.md#mcp-top-level-table) (default `3`)
- http: [`[mcp].http_concurrency`](../configuration/config-file.md#mcp-top-level-table) (default `20`)

Both are tuning knobs: rarely needed, but useful if you're running ~30 stdio servers on a constrained box (lower it) or ~50 HTTP servers (raise it). `0` is refused at startup.

## Connection lifecycle

- **Protocol era**: every connect opens with a `server/discover` probe asking for MCP 2026-07-28 and falls back to `initialize` when the server does not answer as a modern one, the dual-era client the specification describes. The server's answer decides which era the connection speaks; `GET /v1/mcp` and the screen's `/mcp` picker show it. An HTTP server gets the fallback on the same connection, after a probe wait of up to ten seconds that [`[mcp].connect_timeout`](../configuration/config-file.md#mcp-top-level-table) does not shorten. A stdio server gets the probe on a child process of its own and, unless that child answers as a modern server within ten seconds (or half of `connect_timeout`, when that is less), a fresh child for the `initialize` handshake: a server from before the probe existed may swallow a method it does not know and answer nothing afterwards. Once that handshake has succeeded the verdict is kept for the life of the Meka process, so a legacy stdio server pays the probe's wait once. A modern stdio server slower than the window to answer is given `initialize` instead: one that answers it is spoken to as legacy until Meka restarts, one that does not fails its connect and is probed again on the retry.
- **Reconnection** is automatic for all transports (stdio, plain HTTP, OAuth-authenticated HTTP) when the transport closes mid-session. HTTP transports make five attempts 1s, 2s, 4s and 8s apart; stdio gets one immediate retry. A request that finds the transport closed before it is sent goes out on the new connection, and a resource read or a prompt render whose connection closes before the answer is asked again there. A tool call that was sent is never sent again, since the server may have run it: when the connection closes before the server answers (the server exits under the call, or a proxy cuts the response stream of a connection that stands), the call fails saying it may have run, and the connection is mended for the next call. A server with a `headers_helper` is also reconnected once when it rejects a request as unauthorized with an HTTP 401, since the helper runs again on every connect, and the request is sent again on the new connection; requests rejected together share that reconnect, and none is tried again for a minute after one, so a server that keeps rejecting the helper's token, at the handshake or after it, answers each request with its own rejection in the meantime. A request still running on a connection a reconnect replaces finishes there. Every subscription the model made is carried over onto the new connection without asking for another reconnect if that fails. The reconnect runs on a blocking thread to work around an upstream rmcp bug where the auth future is `!Send`.
- **Exit**: a connect still in flight when Meka exits is ended with it, and the child process it was spawning is killed, so a stdio server that ignores a closed stdin does not outlive Meka that way.
- **Failed initial connect** is retried in the background with its own backoff (5s doubling to a 5 minute ceiling) until the server comes up, and the server's tools are registered into every live session when it does. A server that is slow to boot, or that starts after Meka, therefore recovers on its own rather than staying `failed` for the life of the process. This matters most for a `required` server, where every turn is refused until it connects. A connect whose first `tools/list` fails, or runs past [`[mcp].connect_timeout`](../configuration/config-file.md#mcp-top-level-table), is a failed connect too, with the listing's error as its cause, so the server's resources and prompts are unavailable until a retry lists its tools; a server that answers `tools/list` with "method not found" has no tools and is connected.
- **Session-expired recovery**: on a 2025-11-25 connection rmcp transparently re-initializes HTTP sessions on 404 / JSON-RPC `-32001`. Meka relies on this; no per-call handling is required. A 2026-07-28 connection has no session to expire.
- **Cancellation**: when the agent cancels a tool call (e.g. Ctrl-C), Meka sends `notifications/cancelled` to the server with the in-flight request id so the server can stop work.
- **Timeouts**: tool calls default to 10 minutes; override with `MEKA_MCP_TOOL_TIMEOUT`, a duration such as `20m`. A question a server asks mid-call ends with the call, however long the host would otherwise wait for an answer.
- **Tool list refresh**: on `tools/list_changed`, Meka re-discovers the server's tools and hot-swaps them in the registry; no restart needed. Where a server's tools sit in a request does not depend on when it listed them, so a listing that changes nothing leaves every request as it was. A sub-agent takes the servers' tools its parent holds when it is started or followed up, each at the level its parent holds it at, and asks no server for them; a tool a server lists while the sub-agent works reaches it at its next follow-up, once its parent holds the tool. A call through a tool listed before a change is held to the server's listing as it stands, a sub-agent's as much as one made in the round the change landed in: it goes to the tool of the same name the server lists now, restarted or not, and is refused when the level that tool needs has been raised since, or the server offers it no longer. A 2026-07-28 server sends nothing unsolicited, so Meka opens one `subscriptions/listen` stream per connection asking for every list change and for the resources the model subscribed to; the stream is reopened whenever that set changes, and again, after a short backoff, when the server ends it or a proxy cuts it while the connection stands.
- **Progress notifications**: MCP tool calls attach a per-request `progressToken`; incoming `notifications/progress` render as a live status line under the tool invocation.
- **Call identity**: `tools/call` carries two extra keys in `_meta` alongside the progress token. `meka/sessionId` is the id (a UUID) of the session the call came from, letting a server scope per-session state (a cache, a workspace, an audit trail) to one conversation; a sub-agent reports its own child session id. `meka/toolUseId` is the provider's tool-use id for the call. Both are absent for calls made outside a session, such as connection-time handshakes.
- **Server instructions**: `InitializeResult.instructions` is captured once per connection and delivered in the per-turn context (sanitized and truncated to 2048 chars) under `[MCP server instructions]`, to an agent that has a tool of the server, deferred or not, or one of the tools for [resources and prompts](#resources-and-prompts). A server that connects late, or reconnects with different instructions, is announced as a change rather than rewriting anything already sent.
- **stdio server logs**: a stdio server's own stderr (many servers log there) is captured, not inherited, so it never corrupts the screen display. Each line is re-emitted on Meka's `tracing` stream at `debug` level tagged with the server name, so it stays silent at default verbosity and surfaces under `-v` / `RUST_LOG`.
- `resources/list_changed`, `prompts/list_changed`, and `resources/updated` notifications are logged at `info`/`debug` level.

## Server-to-client features

| Feature | Meka behavior |
|---------|----------------|
| `elicitation/create` | Routed to the calling session's host (screen / ACP form or URL prompt, or an HTTP session's `elicitation.requested` event when it declared `supports_elicitation`) when the tool calls in flight on the connection it arrived on all come from one session. It waits a minute for an answer, or an approval's thirty minutes on an HTTP session that declared `answers_prompts_on_return` while no request holds its turn, and never longer than the call that asked. Declined, with a warning, when no tool call is in flight on that connection, when the user does not answer in time, or when two sessions have calls in flight on it: the protocol ties an elicitation to nothing that names the call that provoked it, so routing it would be a guess. A call still running on a connection a restart or a reconnect replaced is that connection's, and its server's questions go to its own session. A URL elicitation is declined the same way unless its URL is an `http` or `https` URL: the screen opens it with the system's opener and a client may do the same, and neither is handed a file, a share or another application's scheme. Every surface shows and opens the URL as parsed. |
| `input_required` | How a 2026-07-28 server asks: inside the answer to `tools/call`, `resources/read` or `prompts/get`, instead of with a request of its own. An elicitation in a tool call's answer goes to the same prompt as above, and the call is sent again with the user's answer and the server's opaque state, up to ten rounds, all under the one tool-call timeout; an interrupt ends the wait for an answer as it ends the call. In a resource read or a prompt render there is no call to route it to, so it is declined. Sampling and roots are never asked for, because Meka declares neither. |
