# File operations

## `file_read`

Read the contents of a file at a given path. Supports text files and images.

**Permission:** Read

### Parameters

| Name | Type | Required | Description |
|------|------|----------|-------------|
| `path` | string | yes | The file path to read |
| `start` | integer | no | First line to return, counted from 1 (default: 1) |
| `end` | integer | no | Last line to return, inclusive (default: 2000 lines from `start`) |
| `regex` | string | no | Return matching `line:text` rows (capped, exact value advertised in the tool's parameter schema) instead of a line range; the line numbers are valid `start` values. Skipped for image files. |
| `scratchpad` | string | no | Save output to the scratchpad under this name |

### Behavior

- A read without `end` returns 2000 lines from `start`. Every windowed read ends with a notice naming the range shown and the file's line count; when the read stopped short of the end of the file, whether because of that default or an explicit `end`, the notice also names the line to continue from. A definitive answer drawn from a silent truncation is worse than an error.
- `start` and `end` count from 1 and include both ends, the way `regex` matches, editors and compilers name lines, so a line number from any of them is a valid `start`. A `start` of 0 is refused rather than shifted, and so is an `end` before the `start`.
- A single read holds at most 16 MiB in memory. Asking for the whole of a file larger than that is refused, because there is no bounded way to return it; asking for a *window* of one is not, and streams past everything outside the window. So a command-output capture larger than the ceiling stays readable a page at a time, which is what [`shell_execute`](shell.md) promises when it spills one to a file.
- A read that shows the whole file returns it byte for byte, so a CRLF file stays CRLF and an `old_string` copied out of it applies as written. A windowed read normalizes line endings to `\n`; if a later `file_edit` misses for that reason it says so.
- Where the editor serves the file under [ACP](../usage/acp.md), which takes [`[acp].client_filesystem`](../configuration/config-file.md#acp), it is asked for the whole document and the window is applied here, so both the truncation notice and the freshness fingerprint describe the document rather than the slice.
- `regex` runs the pattern against each line and returns `line:content` rows (like `grep -n`). It bypasses `start`/`end` and is meaningless on image content. Where the editor serves the file under [ACP](../usage/acp.md), it searches the editor's copy, like any other text read, so a search and the edit that follows it see the same document.

### Image files

Recognized image extensions are returned as base64-encoded multimodal content:

- **Provider-native** (pass-through): `.png`, `.jpg`/`.jpeg`, `.gif`, `.webp`
- **Convertible** (decoded and re-encoded as PNG transparently): `.bmp`, `.tif`/`.tiff`, `.ico`, `.hdr`, `.exr`, `.tga`, `.pbm`/`.pgm`/`.ppm`/`.pnm`, `.qoi`, `.dds`, `.ff`/`.farbfeld`
- **Unsupported** (fall through to text read, which will fail on binary): `.svg`, `.jxl`, `.heic`, `.avif`

Images are refused if the final payload exceeds 3.75 MB (~5 MB base64). Conversion can enlarge an image, so a small TIFF may produce a too-large PNG.

Every image `file_read` returns is decoded before it is sent, including the pass-through formats, and one that does not decode is a tool error naming the failure. The same door covers `web_fetch`, `image_render`, and an image a client attaches over ACP or the HTTP API. The decode is not about the extension: a truncated or corrupt PNG keeps a valid signature, so nothing short of decoding it tells the two apart. It matters because a broken image is not refused where it is read but inside the provider, by which time it sits in a tool result the session has already saved and every later turn re-sends.

The check is strict, including PNG chunk checksums, so a damaged file that some viewers still render is refused here. That is deliberate: Meka cannot know which decoder is on the other end, and being wrong the other way puts an image the provider rejects into the session permanently. The error names what failed, so a file reported as corrupt is worth re-exporting.

JPEG is decoded through a separate strict path rather than the shared one. The library Meka uses for every other format hardcodes its JPEG decoder into a permissive mode with no way to switch it off, and that mode returns a picture for a stream truncated to a tenth of its bytes; the file is the one most likely to arrive truncated, so it gets a decoder configured to say so. Truncation at any depth, and a scan corrupted in place, are both refused.

Three cases are *not* verified, and the last two are gaps rather than decisions:

- **An image too big to decode**: one whose pixel count would cost more than 128 MiB, roughly 33 megapixels. The ceiling exists to stop a crafted file exhausting Meka's own memory, and declining to decode achieves that; refusing as well would reject legitimate images, since a 6000x6000 screenshot compresses to a few hundred kilobytes and is inside Anthropic's 8000 px single-image cap. Such a file is passed through and the provider decides. Note that Meka cannot downscale one either, so it also bypasses the 2000 px multi-image cap the Claude provider applies.
- **Frames after the first of an animated GIF or WebP**: the decoder reads one frame, so damage confined to later frames is not seen.
- **An image arriving from an [MCP server](../usage/mcp.md)**, which sniffs magic bytes only rather than decoding a payload Meka did not produce, and **a conversation restored by `meka session import`**, whose message content is stored as supplied. A broken image through either door reaches the provider; the [degrade-and-retry](../usage/sessions.md#rewinding-a-session) is what recovers the session when it does.

Only read image files when the current model supports vision input; text-only models will either error or silently drop the image block.

### Examples

Read an entire file:

```text
> show me the contents of src/main.rs
```

Read lines 10-20:

```text
> show me lines 10 through 20 of src/main.rs
```

---

## `file_edit`

Modify a file. Supports two modes: **replace** (swap `old_string` for `new_string`) and **insert** (place content before or after `old_string` while preserving the anchor). The file must have been read with `file_read` first (unless `force` is set).

**Permission:** Workspace

### Parameters

| Name | Type | Required | Description |
|------|------|----------|-------------|
| `path` | string | yes | The file path to edit |
| `old_string` | string | yes | The exact string to find (acts as anchor in insert modes) |
| `new_string` | string | one of three | Replace mode: replacement for `old_string` (an empty string deletes it) |
| `insert_before` | string | one of three | Insert mode: text inserted immediately before `old_string` (anchor preserved) |
| `insert_after` | string | one of three | Insert mode: text inserted immediately after `old_string` (anchor preserved) |
| `replace_all` | boolean | no | Apply to every occurrence (default: false). If false and `old_string` matches more than once, the edit is refused as ambiguous |
| `force` | boolean | no | Proceed despite the file not having been read first, or having changed since it was read (default: false) |
| `scratchpad` | string | no | Save output to the scratchpad under this name |

Exactly one of `new_string`, `insert_before`, or `insert_after` must be provided. Mixing modes is refused.

### Behavior

- A path outside the [workspace roots](../usage/permissions.md#the-workspace-boundary) is refused unless the level is `unrestricted`; the refusal names the roots a write may land under.
- If `old_string` matches more than once and `replace_all` is not set, the edit is **refused**. Add surrounding context to make the anchor unique, or set `replace_all` to change every occurrence.
- To delete text, use replace mode with an empty `new_string`.
- The file must have been previously read with `file_read` on the same path. This prevents blind edits. Set `force` to bypass this requirement.
- The read must still be **valid**. Meka records the file's modification time and size when it is read, and refuses an edit if either has changed since:

  ```text
  Tool error: file 'src/main.rs' changed on disk after you read it. Something
  else wrote to it (a shell command, another agent, or the user). Read it again
  before editing so you are not overwriting that change, or set force=true to
  edit anyway.
  ```

  This is a deliberately different message from the never-read case, because the next move differs: re-read to see what changed, then decide whether the edit still applies. Anything can be the other writer, a `shell_execute` running `sed -i`, a [background task](../usage/background.md), or you in another window. `file_write` and a successful `file_edit` both re-record the file, so consecutive edits never trip it.

  A read served by the editor under [ACP](../usage/acp.md) is checked against the editor, not the disk. Those are two different documents that share a path: the editor serves its own copy of every file it owns, saved or not, so comparing one to the other would fire every time you save a file nobody edited and stay silent when you rewrite the buffer the agent is about to edit. Meka fingerprints what the editor served and compares it against what the editor serves when the edit arrives, which it fetches anyway. Editing the buffer, or the editor reloading a file something else rewrote, is reported:

  ```text
  Tool error: file 'src/main.rs' changed in the editor after you read it. Someone
  edited the buffer, or the editor reloaded the file. Read it again before editing
  so you are not overwriting that change, or set force=true to edit anyway.
  ```

  Saving does not trip it: the document is unchanged, only the bytes on disk moved.
- If `old_string` is not found, the tool returns an error (without modifying the file).
- On success, the response includes a small ±3-line snippet (with line numbers, lines truncated at 200 chars) around the first edited site so you can confirm the change landed without re-reading the file.

---

## `file_write`

Create or overwrite a file with the given content.

**Permission:** Workspace

### Parameters

| Name | Type | Required | Description |
|------|------|----------|-------------|
| `path` | string | yes | The file path to write |
| `content` | string | yes | The content to write to the file |
| `force` | boolean | no | Proceed despite the file having changed since it was read, or existing but being unreadable (default: false) |
| `scratchpad` | string | no | Save output to the scratchpad under this name |

### Behavior

- Creates parent directories if they do not exist.
- A path outside the [workspace roots](../usage/permissions.md#the-workspace-boundary) is refused unless the level is `unrestricted`; the refusal names the roots a write may land under.
- Overwrites the file if it already exists.
- Overwriting an **existing** file is subject to the same staleness check as `file_edit`: if the file was read and has changed since, the write is refused with the message shown above and `force` is the way past it. A whole-file rewrite is the more destructive of the two, so it is not the more permissive one. Creating a new file needs no prior read.
