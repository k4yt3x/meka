# Gemini Interactions

Google's **Interactions API** (`POST {base_url}/interactions`) with a Gemini API key. Meka uses it
statelessly: every request carries the whole conversation and `store: false`, so nothing depends on
what Google keeps.

## Setup

```console
$ meka account add gemini --backend gemini-interactions
$ meka profile add work --account gemini --model gemini-4-neon
```

```toml
default_profile = "work"

[accounts.gemini]
backend = "gemini-interactions"

[profiles.work]
account = "gemini"
model   = "gemini-4-neon"
```

`meka account add` prompts for the API key, or reads it from stdin with `--api-key-stdin`.

## Configuration

### `base_url`

Defaults to `https://generativelanguage.googleapis.com/v1beta`, the API's beta version: tool
retrieval, which loads a [deferred tool](#deferred_tools) without rewriting the prompt cache, is
served there alone. Meka appends `/interactions`, so the stable version is a `base_url`, as is a
gateway that serves the protocol:

```toml
base_url = "https://generativelanguage.googleapis.com/v1"
```

An account with a `base_url` loads deferred tools by `append` unless its profile sets
[`deferred_tools`](#deferred_tools).

### `effort`

Sent as `generation_config.thinking_level`, verbatim; `minimal`, `low`, `medium`, `high` and
`xhigh` are the levels Google documents. When unset the field is omitted and the model thinks at
its own default. The endpoint rejects a level the model does not have. See the
[`effort`](../configuration/config-file.md#effort) reference.

### `deferred_tools`

How a deferred tool is loaded, `native`, `append` or `indirect`. Unset is `native` on an account
with no `base_url` and `append` on one with a `base_url`. Under `native` the request declares
`tool_search` as the endpoint's own search item, executed by the client, and `tool_load` is not
used: the model calls it with a `query` to find a tool or with `names` to load tools by exact
name, Meka answers a load with the tools' declarations, and the `tools` array never changes, so a
load rewrites nothing the endpoint cached. A keyword search loads as well: every deferred tool
among the results it returns, up to ten, is declared with the answer. Under `append` a loaded tool
joins the array on the next request. Under `indirect` the array never changes either: a load answers with the schema as
text and the model calls the tool through `tool_call`.

The API's stable version rejects the item, and a model without tool search answers `400` with
`tool search is not supported for this model`; set `deferred_tools` to `append` or `indirect` on a
profile for either. See the [`deferred_tools`](../configuration/config-file.md#deferred_tools)
reference.

### `reasoning_summary`

Whether a request asks for `generation_config.thinking_summaries: "auto"`, the digest Meka shows as
the model's thinking. Defaults to `true`; set it `false` for a model or an endpoint that rejects
the field. A short think may stream no summary even when one is asked for. See the
[`reasoning_summary`](../configuration/config-file.md#reasoning_summary) reference.

### `max_output_tokens`

Sent as `generation_config.max_output_tokens` when set; unset, the endpoint applies its own. The
endpoint returns at most 64K output tokens for one request whatever the cap says. A reply that
reaches either limit ends there, as cut at the output limit: Meka does not ask the endpoint to
continue a long reply.

### Sampling and other fields

On this API the sampling fields live inside `generation_config`, beside the three Meka writes
there, so they go in a table of that name under the profile's
[`parameters`](../configuration/config-file.md#parameters):

```toml
[profiles.work.parameters.generation_config]
temperature    = 0.3
top_p          = 0.95
seed           = 7
stop_sequences = ["END"]
```

Meka adds those keys to the object it sends. `thinking_level`, `thinking_summaries` and
`max_output_tokens` are refused there, naming the profile key that decides each. From a shell the
table is set whole:

```console
$ meka profile set work parameters.generation_config '{ temperature = 0.3, top_p = 0.95 }'
```

The endpoint ignores a key it does not know inside `generation_config` and rejects an unknown
top-level field (`Unknown parameter 'temperature'.`), so a sampling field set as a plain parameter
fails the request.

## Thinking and what goes back

Every reply opens with a `thought` step carrying a signature: the model's reasoning, encrypted,
which the endpoint requires back ahead of any function call the reply made. Meka records it with
the origin of the endpoint that signed it and sends it back to that endpoint alone, with the summary
it showed. What the conversation holds from elsewhere goes as this protocol has room for it:

- A thought signed by another endpoint (a session that moved between a gateway and Google, say)
  goes as its summary, unsigned.
- Another provider's reasoning goes as an unsigned thought when it is a summary. Raw reasoning text
  has no place on this API and is not sent.
- A function call that no thought of this endpoint leads, such as one another provider made, goes
  behind a thought carrying `skip_thought_signature_validator`, the placeholder signature Google
  documents for calls the API did not generate.

A signature is not tied to the model, so switching between Gemini models on one endpoint keeps the
thoughts. See [What a profile switch carries](../usage/sessions.md#what-a-profile-switch-carries)
for the other direction.

## Tools

Function tools, declared flat in `tools`. A deferred tool is not in the array: under
[`deferred_tools = "native"`](#deferred_tools) a load declares it in the result of the endpoint's
`tool_search` and the array stays as it was, under `append` a loaded tool joins the array on
the next request, and under `indirect` it is called through `tool_call` and never joins. A tool name may be up to 128 bytes; a longer one is cut, as
on the other backends (see [`max_tool_name_bytes`](../configuration/config-file.md#max_tool_name_bytes)).
The endpoint's own server-side tools are not used, its server-side tool retrieval among them.

## Quota and fallbacks

A `429` naming `quota_exceeded`, the key's daily quota, and a `402` end the turn as the account
being out of quota, which a profile's [`fallbacks`](../configuration/config-file.md#fallbacks) take
over at once. Any other `429` and every `5xx` are retried with backoff first. An input past the
model's window (`The input token count exceeds the maximum number of tokens allowed`) compacts the
session and retries, as on the other backends.

## API details

**Endpoint:** `POST {base_url}/interactions`
**Auth:** `x-goog-api-key: <api key>`
**Streaming:** SSE, always. `complete` folds the stream internally rather than issuing a separate
non-streaming request.

Request body fields Meka sets: `model`, `input` (the conversation as steps), `system_instruction`
(the system prompt, when non-empty), `tools`, `store: false`, `stream: true`, and inside
`generation_config` the three keys above, each only when it has a value. Any other field goes in
the profile's [`parameters`](../configuration/config-file.md#parameters).

Usage is counted the way the other backends count it: `total_cached_tokens` as cache reads, taken
out of the input they are part of, thought tokens as output, and what the endpoint's own tools read
as input. A step of a type Meka does not read is kept in the session's record as it came and is not
sent back.
