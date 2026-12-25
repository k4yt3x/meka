# OpenAI Chat Completions

The **Chat Completions API** (`POST {base_url}/chat/completions`) with an API key. Works against OpenAI and any endpoint implementing that format: Ollama, vLLM, LM Studio, OpenRouter, Synthetic, LiteLLM.

This is *not* the legacy `/v1/completions` endpoint, which is a different protocol: a bare `prompt` string in, `choices[].text` out, no tool calling. Several of those same servers also expose it; Meka does not implement it.

For the same key against OpenAI's newer protocol, see [`openai-responses`](./openai-responses.md).

## Configuration

| Setting | Value |
|---------|-------|
| Account `backend` | `openai-chat-completions` |
| Default base URL | `https://api.openai.com/v1` |
| Credential | API key (`sk-...`) kept in the store |
| Auth method | Bearer token (`Authorization: Bearer <key>`) |

### Quickest start

```bash
meka account add openai --backend openai-chat-completions
meka profile add work --account openai --model gpt-6.3-astra
```

`meka account add` prompts for your OpenAI API key, saves it to the store, and writes the
`[accounts.openai]` table. To read the key from a pipe instead of prompting, pass
`--api-key-stdin`. `meka profile add` then writes the profile that names the model.

### Config file

The two commands write this for you (the key stays in the store, not here):

```toml
default_profile = "work"

[accounts.openai]
backend = "openai-chat-completions"

[profiles.work]
account = "openai"
model   = "gpt-6.3-astra"
```

## Supported models

Any model reachable over the Chat Completions API that supports tool calling. For OpenAI's current line-up, see [OpenAI's models overview](https://platform.openai.com/docs/models); `meka profile add` suggests `gpt-6.3-astra` for a profile on an OpenAI account. Against a compatible endpoint the valid names are that server's: whatever Ollama, vLLM, LM Studio or OpenRouter serves. Meka forwards the model string verbatim and doesn't gate which strings are valid.

## Custom base URL

To use an OpenAI-compatible endpoint, set the account's `base_url` when creating it:

```bash
# Ollama (no real key; pipe a placeholder)
printf 'unused' | meka account add ollama --backend openai-chat-completions \
    --base-url http://localhost:11434/v1 --api-key-stdin
meka profile add llama --account ollama --model llama3

# OpenRouter
meka account add openrouter --backend openai-chat-completions \
    --base-url https://openrouter.ai/api/v1
meka profile add sonnet --account openrouter --model anthropic/claude-sonnet-5.5
```

The resulting tables (the key, if any, lives in the store):

```toml
[accounts.ollama]
backend  = "openai-chat-completions"
base_url = "http://localhost:11434/v1"

[profiles.llama]
account = "ollama"
model   = "llama3"
```

## API details

**Endpoint:** `POST {base_url}/chat/completions`

**Tool format:** Tools are sent as function definitions:

```json
{
  "type": "function",
  "function": {
    "name": "file_read",
    "description": "Read the contents of a file at the given path.",
    "parameters": { "type": "object", "properties": { ... } }
  }
}
```

**Tool calls:** A call in a reply is read as the API defines a function call: `type: "function"`, an `id`, and the function's `name`. One that lacks any of the three, or states another type, is kept in the session as it came and is never run.

**Tool results:** Sent back as messages with `role: "tool"` and the corresponding `tool_call_id`.

**Deferred tools:** Chat Completions has no way to load a tool but the `tools` array, so a profile's [`deferred_tools`](../configuration/config-file.md#deferred_tools) takes `append`, the default, under which a loaded tool joins the array and the next request rewrites the endpoint's prompt cache, or `indirect`, under which the array never changes and the agent calls a loaded tool through `tool_call`. `native` is refused.

**Body fields Meka writes:** `model`, `messages`, `tools`, `stream`, `stream_options` (see Usage below), `reasoning_effort` (when `effort` is set) and `max_completion_tokens` (when `max_output_tokens` is set). Any other field goes in the profile's [`parameters`](../configuration/config-file.md#parameters), as [OpenAI's API reference](https://platform.openai.com/docs/api-reference/chat/create) names it or as the server names its own (`top_k`, `min_p`, `repetition_penalty`, OpenRouter's `provider`), and one of the fields above is refused there. A server that reads `max_tokens` and not `max_completion_tokens` takes it there, with `max_output_tokens` left unset. With `n` above 1, Meka reads the first answer.

**Streaming:** Uses Server-Sent Events (SSE) with `data: {...}` lines. The stream ends with `data: [DONE]`. A compaction asks the way the session's turns do: streamed, or whole under `--no-stream` or [`display.stream`](../configuration/config-file.md#displaystream) set to `false`.

**Usage:** a streamed request asks for its usage with `stream_options.include_usage`, which OpenAI's own API needs before it reports any; an endpoint that rejects the field takes the account's [`stream_usage`](../configuration/config-file.md#stream_usage) set to `false`. The `cached_tokens` and `cache_write_tokens` an endpoint reports under `prompt_tokens_details` count as cache reads and cache writes in `/status` and the per-turn usage line.

**Reasoning:** the `reasoning_content` an endpoint streams (or `reasoning`, as vLLM and OpenRouter spell it) is shown as thinking, kept in the session, and sent back on every later request as the assistant message's `reasoning_content`. DeepSeek's thinking mode rejects a request with tools that omits an earlier turn's reasoning; the other endpoints accept or ignore it. Readable reasoning another backend recorded goes back the same way, Claude's thinking and a Responses summary among it; a Claude signature or sealed reasoning is never sent here.
