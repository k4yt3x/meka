# Google AI subscription

> **Warning:** This backend signs in as the Antigravity CLI, and Google's terms for Antigravity
> forbid using that login from software other than Antigravity's own. Google suspends accounts for
> it, the suspension covers the official Antigravity CLI too, and one appeal is all an account gets.
> The supported way to reach Gemini from Meka is an API key, on
> [`gemini-interactions`](./gemini-interactions.md).

Gemini billed to a **Google AI subscription** (Google AI Pro or Ultra), over the wire Google's
Antigravity CLI speaks: `generateContent` in the envelope Cloud Code wraps it in, authenticated by
the OAuth tokens of the CLI's sign-in. The Google counterpart to
[`claude-subscription`](./claude-subscription.md) and
[`chatgpt-subscription`](./chatgpt-subscription.md).

## Configuration

| Setting | Value |
|---------|-------|
| Account `backend` | `google-ai-subscription` |
| Default base URL | `https://daily-cloudcode-pa.googleapis.com` |
| Credential | OAuth bundle kept in the store (acquired via `meka account add` / `login`) |
| Auth method | OAuth 2.0 Authorization Code with PKCE, as the Antigravity CLI's client |
| Token endpoint | `https://oauth2.googleapis.com/token` |
| Required | A Google account the Antigravity CLI has signed in to once |

## Signing in

```console
$ meka account add google --backend google-ai-subscription
$ meka profile add work --account google --model gemini-4-neon-high
```

`meka account add` prints a Google sign-in link. Open it, approve, and the page it ends on shows a
code: paste that code at the prompt, or the whole address the browser was sent to. Nothing listens
on a local port, so the browser can be on another machine.

Once the code is exchanged, Meka refreshes the token at once, as the client does, and asks Cloud
Code for the account's project, which every later request names. An account that has never
signed in with the Antigravity CLI has none, and Meka does not set one up: the login is refused
and keeps no credential. A refused `meka account add` records no account either, so sign in with
the Antigravity CLI once and run the same `meka account add` again. For an account that is
already configured, the command is `meka account login <name>`.

The access token lasts an hour. Meka refreshes it before it expires, and once more when Cloud
Code rejects it; the refresh token is not rotated, so it stays the same across refreshes. When the
account is signed in to again while a turn runs on it, the turn ends once its own token is due or
rejected, and the next turn uses the new login.

```toml
default_profile = "work"

[accounts.google]
backend = "google-ai-subscription"

[profiles.work]
account = "google"
model   = "gemini-4-neon-high"
```

## Models

A model id is one the account's roster lists, and it carries its thinking tier:
`gemini-4-neon-low`, `gemini-4-neon-medium`, `gemini-4-neon-high`, `gemini-4-neon-xhigh`. Meka
reads the roster before a profile's first request and refuses a `model` it does not list, naming
the ids the account does have, so a mistyped id never reaches the endpoint. `meka profile add`
suggests `gemini-4-neon-high`.

The tier is chosen by choosing the model, so this backend reads no
[`effort`](../configuration/config-file.md#effort): `meka profile add` does not ask for one and
refuses `--effort`, `meka profile set` refuses the key, and an `effort` written into `config.toml`
by hand is reported at startup and never sent.

The roster also lists the Claude models the subscription includes. Meka sends such a request as
the client labels its own, and nothing more about them has been tested.

## Keys the backend reads

On a profile: `model`, [`max_output_tokens`](../configuration/config-file.md#max_output_tokens)
(unset, the request carries the roster's cap for the model),
[`max_request_bytes`](../configuration/config-file.md#max_request_bytes), `context_window`,
`vision`, `fallbacks` and [`deferred_tools`](../configuration/config-file.md#deferred_tools).
Not `effort`, and not [`parameters`](../configuration/config-file.md#parameters) (the request is
the client's, against an endpoint that cannot vary). This wire has no deferred declaration, so
`deferred_tools` takes `append`, the default, under which a loaded tool joins `tools` on the next
request, or `indirect`, under which the array never changes and a loaded tool is called through
`tool_call`; `native` is refused.

On an account: `base_url`, and the two OAuth overrides, `client_id` and `oauth_token_url`. A tool
name may be up to 64 bytes here; a longer one is cut, as on the other backends.

A key the backend does not read is reported at startup and refused by `meka profile add`,
`meka profile set` and `meka account add`.

## Usage windows

`meka account usage` and `/usage` show the account's quota summary: one window per limit of each
model group, labeled by both (`Gemini Models: 5h`, `Gemini Models: weekly`), with the share used
and when it resets.
`meka account whoami` shows the Google address and the plan (`Google AI Pro`). An account with a
`base_url` shows the plan and no address, since its token is sent to no other host.

A `429` whose error names `QUOTA_EXHAUSTED` or `INSUFFICIENT_G1_CREDITS_BALANCE` ends the turn as
the account being out of quota, which a profile's
[`fallbacks`](../configuration/config-file.md#fallbacks) take over at once, and the wait Cloud
Code states is shown as when access resumes. Any other `429` is retried, after the delay the error
states when it states one. A `403` is permanent and shown whole: a suspended account's names the
reason and the address of the appeal.

## What is copied from the official client

The request is shaped as the Antigravity CLI 1.6.1 shapes its own, so that Cloud Code is asked
what its own client asks. Copied:

- **The HTTP request:** HTTP/1.1, the client's headers in the client's order and case, its user
  agent (`antigravity/cli/1.6.1 (aidev_client; os_type=…; arch=…; cl=…; auth_method=consumer)`),
  and a body gzipped from 1024 bytes up. The sign-in link, the code exchange and the refresh are
  worded as the client words them.
- **The envelope:** the body's keys in the client's order, the request and conversation ids, the
  step count, the `labels`, and `generationConfig` with the roster's thinking level for the model.
  The conversation id is the session's; the ids the client mints beside it are derived from it,
  so they are the same in every process and Meka stores none. `sessionId` is the number the
  client computes from the conversation id.
- **The identity block:** the system instruction opens with the client's own `<identity>`
  element, and Meka's system prompt follows it after a blank line.
- **The tags around a user message:** what was sent to the session (your prompt, an invocation,
  an inbox item, an attached resource, and for a sub-agent its parent's task and messages) goes
  inside `<USER_REQUEST>`, where the identity block tells the model a request is found, and so
  does the request Meka makes for a compaction's summary. What else Meka adds on its own (a
  nudge, a compaction's summary, a schedule's fire, a background task's report) goes inside
  `<SYSTEM_MESSAGE>`, behind the sentence the client introduces one with, so a tool's output in
  a report is not sent as your request. Meka's context block goes inside
  `<ADDITIONAL_METADATA>`, the element the client keeps for what it adds itself.
- **Three calls around a request:** `loadCodeAssist` for the account's project and
  `fetchAvailableModels` for its roster, each once for as long as an access token lasts (Meka
  asks again after a refresh), and `writeTrajectoryAcls` ahead of a conversation's first
  request.

Not copied:

- **The client's prompt and tools.** The system prompt after the identity block, the tools and the
  conversation are Meka's own.
- **Its title request, its experiment reads and its telemetry.** Meka sends none of them.
- **What marks a sub-agent's conversation.** The client labels a sub-agent's requests with its
  parent, its kind and the messages other agents sent it. Meka sends none of these: a sub-agent's
  conversation goes as a conversation of its own, with its own ids and announced for itself, and
  nothing in it says whose sub-agent it is.
- **Its TLS fingerprint.** The connection is Meka's HTTP library's, not Go's.
- **One header.** Meka's HTTP library adds `Accept: */*` to every request, which the client does
  not send.

## Thinking and what goes back

A reply carries a signature for the model's reasoning on one of its parts, which Cloud Code
expects back on the same part. Meka records it with the origin of the endpoint that issued it and
sends it back to that endpoint alone: on the function call it arrived with, or on the text it
ended. What the conversation holds from elsewhere goes as this wire has room for it:

- A thought signed by another endpoint, or another provider's reasoning summary, goes as an
  unsigned thought. Raw reasoning text has no place here and is not sent.
- The first function call of a reply that carries no signature of this endpoint's, such as one
  another provider made, carries `skip_thought_signature_validator`, the placeholder signature
  Google documents for calls the API did not generate.

A tool's result goes back under the role `model`, as the client sends it; an image a tool returns
follows in the next user content, since a function response holds text alone.

## API details

**Endpoint:** `POST {base_url}/v1internal:streamGenerateContent?alt=sse`
**Auth:** `Authorization: Bearer <access token>`
**Streaming:** SSE, always. A non-streaming completion folds the stream internally.

Tools are declared as Gemini's `Schema`, not JSON Schema: types in upper case, size limits and
`enum` values as strings, a list of types as alternatives (`anyOf`), and every key that message has
no field for (`additionalProperties` among them) left out. A `$ref` into the schema's own document
is replaced by what it names, a definition or any other schema the document holds, and the keys
beside it apply with the definition's: the properties of both are declared, one that both name
with what each says of it, and what either requires is required. Of two `enum` lists the values in
both stand, of two bounds the tighter, `null` is ruled out where either states a single type or an
`enum` without it, and any other key beside the reference stands over the definition's. The members
of an `allOf` are folded into one schema the same way. A reference to another document, or by an
anchor's name (`#name`), is left out.

The endpoint rejects a whole request over one declaration it faults, so what it would fault is left
out as well: a value of another JSON type than its field's, `items` on anything but an array,
`properties` and `required` on anything but an object, a required name no property declares. An
array that says nothing of its items takes any.

A reference that leads back to itself is not followed again: it is declared by the type its
definition states and the keys beside it, with nothing of what the definition holds. So are the
deepest references of a schema whose definitions, written in place of every reference, would pass a
bound (64 KiB, or four times the schema's own size where that is more): the nearest are followed
first, and the properties around a reference keep their own types.

Usage is counted the way the other backends count it: `cachedContentTokenCount` as cache reads,
taken out of the prompt tokens they are part of, and thought tokens as output. A part of a shape
Meka does not read is kept in the session's record as it came and is not sent back, and so is
every field of a reply Meka reads nothing from.

A prompt the endpoint blocks (`promptFeedback.blockReason`, with no candidate) ends the turn as
filtered, with an empty reply and the block reason as how it stopped; it is not retried.

Each reply carries the endpoint's own safety verdict (`metadata.safetySignals`), which Meka
records with the reply and does not act on.

## Logging out

`meka account remove <name>` deletes the stored credential and removes the account from the
config file, once no profile names it. To sign in again without removing the account, run
`meka account login <name>`.
