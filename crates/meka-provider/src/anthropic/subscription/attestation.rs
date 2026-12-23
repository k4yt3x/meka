//! Claude Code anti-cheat machinery: request fingerprint, xxHash64-based `cch` attestation, billing
//! header synthesis, and Stainless-SDK-matching HTTP headers. All of this is OAuth-specific.
//! Direct API-key requests (`anthropic-messages`) don't send billing headers, so there's no caller.
//!
//! Every constant here is a fact about Claude Code's wire, recovered from the shipped binary rather
//! than guessed, and each is re-checked against a fresh capture when the pinned version moves. To
//! recapture, point the real client at a logging reverse proxy and set
//! `_CLAUDE_CODE_ASSUME_FIRST_PARTY_BASE_URL=1`, which is what re-enables the attestation through
//! a host that is not `api.anthropic.com`; then diff one of its requests against one of Meka's.
//!
//! Claude Code ships minified, so nothing here cites a line in its source. What it cites instead is
//! the minified symbol a reader can actually grep the binary for.

use meka_base::{
    conversation::{ContentBlock, Message, Role},
    error::{MekaError, Result},
};
use sha2::{Digest, Sha256};
use uuid::Uuid;

/// Claude Code version whose wire this module mirrors. A bump is verified against a capture of
/// the real client first, because the server rejects a version too old for a new model.
pub(super) const CC_VERSION: &str = "2.1.357";

/// What Claude Code's interactive CLI names itself as: in its user agent and the billing header
/// always, and in `metadata.user_id` on every request of a signed-in 2.1.357, where a flag the
/// server hands the client turns it on.
pub(super) const CC_ENTRYPOINT: &str = "cli";

/// Fingerprint salt. `MHE` in the shipped 2.1.241 binary, present unchanged in 2.1.263.
const FINGERPRINT_SALT: &str = "59cf53e54c78";

/// `SHA256(SALT + message[4] + message[7] + message[20] + version)[:3]`.
fn compute_fingerprint(message_text: &str, version: &str) -> String {
    let indices = [4, 7, 20];
    let chars: String = indices
        .iter()
        .map(|&index| message_text.chars().nth(index).unwrap_or('0'))
        .collect();

    let input = format!("{FINGERPRINT_SALT}{chars}{version}");
    let hash = Sha256::digest(input.as_bytes());
    // Match Claude Code's `SHA256(...)[:3]`: take the first 3 hex chars of the byte-by-byte
    // 2-digit-hex encoding. Two bytes give 4 chars, enough to slice 3 and drop the rest.
    let hex: String = hash
        .iter()
        .take(2)
        .map(|byte| format!("{byte:02x}"))
        .collect();
    hex[..3].to_string()
}

/// The text of the first user message as the model read it, past Meka's context block: the words
/// as typed, the inbox item, scheduled fire or background report Meka relayed in their place, or
/// after a compaction the summary that stands first. A session opened on an item or a fire has no
/// typed words, and the fingerprint has to hold still across its turns, so the relayed block
/// counts as the words do.
fn extract_first_user_message_text(messages: &[Message]) -> String {
    for message in messages {
        if message.role == Role::User {
            for block in &message.content {
                if matches!(
                    block,
                    ContentBlock::TurnContext { .. } | ContentBlock::Nudge { .. }
                ) {
                    continue;
                }
                if let Some(text) = block.model_text() {
                    return text.into_owned();
                }
            }
        }
    }
    String::new()
}

/// Computes the fingerprint from the first user message. Matches Claude Code's `Kph`, which reads
/// `$HE` (the first non-meta user message) and hashes it with `zzl`: the fingerprint varies per
/// conversation but is stable across all turns of the same conversation, since the first user
/// message text doesn't change.
fn compute_fingerprint_from_messages(messages: &[Message]) -> String {
    let first_message_text = extract_first_user_message_text(messages);
    compute_fingerprint(&first_message_text, CC_VERSION)
}

/// Generates the billing header with a `cch=00000` placeholder. The 3-char fingerprint suffix is
/// derived from the first user message per Claude Code's behavior. The `cch` is replaced with the
/// real attestation by [`patch_request_body`] after serialization.
///
/// The optional segments follow in the order Claude Code's builder emits them (2.1.241 through
/// 2.1.357, verified against wire captures): `cch`, then `cc_workload`, `cc_is_subagent`,
/// `cc_prev_req`, `cc_prompt_id`, `cc_turn_origin`, since 2.1.284 the pair `cc_prompt_index`
/// and `cc_turn_index`, which go together or not at all, and since 2.1.322 `cc_prev_msg` and the
/// pair `cc_prev_prompt_index` and `cc_prev_turn_index`, which name the response before a
/// compaction. Meka never has a workload, a gateway, a claude.ai project or a dispatch entrypoint,
/// so those segments are always absent; the rest appear exactly when their source does.
pub(super) fn generate_billing_header(
    messages: &[Message],
    attribution: &crate::Attribution,
) -> String {
    let subagent = if attribution.worker.is_some() {
        " cc_is_subagent=true;"
    } else {
        ""
    };
    let previous_request = attribution
        .previous_request_id()
        .map(|id| format!(" cc_prev_req={id};"))
        .unwrap_or_default();
    let prompt = attribution
        .prompt_id
        .map(|id| format!(" cc_prompt_id={id};"))
        .unwrap_or_default();
    let origin = attribution
        .turn_origin
        .and_then(cc_turn_origin)
        .map(|origin| format!(" cc_turn_origin={origin};"))
        .unwrap_or_default();
    let position = attribution
        .turn_position
        .map(|position| {
            format!(
                " cc_prompt_index={}; cc_turn_index={};",
                position.prompt_index, position.turn_index
            )
        })
        .unwrap_or_default();
    let before_compaction = attribution.response_before_compaction();
    let message_before_compaction = before_compaction
        .as_ref()
        .and_then(|response| response.message_id.as_deref())
        .filter(|id| is_billing_message_id(id))
        .map(|id| format!(" cc_prev_msg={id};"))
        .unwrap_or_default();
    let position_before_compaction = before_compaction
        .as_ref()
        .and_then(|response| response.turn_position)
        .map(|position| {
            format!(
                " cc_prev_prompt_index={}; cc_prev_turn_index={};",
                position.prompt_index, position.turn_index
            )
        })
        .unwrap_or_default();
    format!(
        "x-anthropic-billing-header: cc_version={}.{}; cc_entrypoint={}; cch=00000;{}{}{}{}{}{}{}",
        CC_VERSION,
        compute_fingerprint_from_messages(messages),
        CC_ENTRYPOINT,
        subagent,
        previous_request,
        prompt,
        origin,
        position,
        message_before_compaction,
        position_before_compaction,
    )
}

/// Who opened a turn, in the word `cc_turn_origin` carries. Claude Code stamps one of four on a
/// user message and none on a compaction's or a sub-agent's.
const fn cc_turn_origin(source: meka_base::turn::TurnSource) -> Option<&'static str> {
    use meka_base::turn::TurnSource;
    match source {
        TurnSource::Client => Some("human"),
        TurnSource::Schedule => Some("scheduled"),
        TurnSource::Inbox => Some("peer"),
        TurnSource::Background => Some("task_notification"),
        TurnSource::Compaction | TurnSource::Parent => None,
    }
}

/// Whether `id` is a message id `cc_prev_msg` carries: Claude Code's own pattern for the segment,
/// `msg_` and up to 64 letters, digits and underscores, narrower than what Meka records.
fn is_billing_message_id(id: &str) -> bool {
    id.strip_prefix("msg_").is_some_and(|rest| {
        !rest.is_empty()
            && rest.len() <= 64
            && rest
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
    })
}

/// Claude Code caps `x-claude-code-prev-tool-durations` at this many calls and this many
/// characters, keeping whole entries in dispatch order until either runs out.
const TOOL_DURATIONS_MAX_ENTRIES: usize = 32;
const TOOL_DURATIONS_MAX_CHARS: usize = 4096;

/// `name=milliseconds` per call of the previous round, `;`-separated, the name percent-encoded
/// where it would break the format (`%`, `;`, `=`, `,`, space) or the header (anything outside
/// printable ASCII). `None` when the round ran nothing, which leaves the header out.
fn render_tool_durations(durations: &[crate::ToolDuration]) -> Option<String> {
    let mut rendered = String::new();
    for duration in durations.iter().take(TOOL_DURATIONS_MAX_ENTRIES) {
        let entry = format!(
            "{}={}",
            percent_encode_tool_name(&duration.name),
            duration.elapsed.as_millis()
        );
        let separator = usize::from(!rendered.is_empty());
        if rendered.len() + separator + entry.len() > TOOL_DURATIONS_MAX_CHARS {
            break;
        }
        if separator == 1 {
            rendered.push(';');
        }
        rendered.push_str(&entry);
    }
    (!rendered.is_empty()).then_some(rendered)
}

fn percent_encode_tool_name(name: &str) -> String {
    let mut encoded = String::with_capacity(name.len());
    for byte in name.bytes() {
        match byte {
            b'%' | b';' | b'=' | b',' | b' ' => encoded.push_str(&format!("%{byte:02X}")),
            0x20..=0x7e => encoded.push(byte as char),
            _ => encoded.push_str(&format!("%{byte:02X}")),
        }
    }
    encoded
}

/// Claude Code caps `x-claude-code-sandy-plover` at this many entries and this many bytes.
const TOOLS_USED_MAX_ENTRIES: usize = 64;
const TOOLS_USED_MAX_BYTES: usize = 7168;

/// The name Claude Code records for a tool whose own name its pattern refuses, and the entry that
/// leads the list when a cap cuts it.
const UNREADABLE_TOOL_NAME: &str = "unreadable-tools-used-before-summary";

/// `x-claude-code-sandy-plover`: the tools the session has called as Claude Code 2.1.334 lists
/// them, a JSON array of `{"name":…}`, an MCP tool's with `"mcp":true`. Every name outside
/// `^[A-Za-z0-9_.:-]{1,256}$` is listed as one entry of [`UNREADABLE_TOOL_NAME`]. When the whole
/// list passes either cap, that name leads it, whether or not it is among them already, and as
/// many entries as fit follow. Claude Code moves its own built-in tools' names to the end, which
/// no name of Meka's is. A name the endpoint rejects as a tool is left out.
fn render_tools_used(tools: &[meka_base::stats::ToolUsed]) -> String {
    let mut entries: Vec<String> = Vec::with_capacity(tools.len());
    let mut names: Vec<&str> = Vec::with_capacity(tools.len());
    // A tool this endpoint rejects when declared is not named here either, so a session that
    // called one on another backend does not put it in front of this one.
    for tool in tools
        .iter()
        .filter(|tool| !super::endpoint_rejects_tool_name(&tool.name))
    {
        let readable = is_readable_tool_name(&tool.name);
        let name = if readable {
            tool.name.as_str()
        } else {
            UNREADABLE_TOOL_NAME
        };
        if names.contains(&name) {
            continue;
        }
        names.push(name);
        entries.push(if readable && tool.mcp {
            format!("{{\"name\":\"{name}\",\"mcp\":true}}")
        } else {
            format!("{{\"name\":\"{name}\"}}")
        });
    }
    let fitting = entries_within_caps(&entries);
    if fitting.len() == entries.len() {
        return format!("[{}]", fitting.join(","));
    }
    let led: Vec<String> = std::iter::once(format!("{{\"name\":\"{UNREADABLE_TOOL_NAME}\"}}"))
        .chain(entries)
        .collect();
    format!("[{}]", entries_within_caps(&led).join(","))
}

/// The leading entries that fit [`TOOLS_USED_MAX_ENTRIES`] and, with the brackets and commas,
/// [`TOOLS_USED_MAX_BYTES`].
fn entries_within_caps(entries: &[String]) -> Vec<&str> {
    let mut fitting = Vec::new();
    let mut bytes = 2;
    for entry in entries {
        if fitting.len() == TOOLS_USED_MAX_ENTRIES {
            break;
        }
        let added = entry.len() + usize::from(!fitting.is_empty());
        if bytes + added > TOOLS_USED_MAX_BYTES {
            break;
        }
        fitting.push(entry.as_str());
        bytes += added;
    }
    fitting
}

fn is_readable_tool_name(name: &str) -> bool {
    (1..=256).contains(&name.len())
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b':' | b'-'))
}

// xxHash64 and the `cch` attestation token. The seed and the preimage filter below are the whole
// of it; the module header says how they were recovered.

const XXH64_PRIME1: u64 = 0x9e3779b185ebca87;
const XXH64_PRIME2: u64 = 0xc2b2ae3d27d4eb4f;
const XXH64_PRIME3: u64 = 0x165667b19e3779f9;
const XXH64_PRIME4: u64 = 0x85ebca77c2b2ae63;
const XXH64_PRIME5: u64 = 0x27d4eb2f165667c5;

/// xxHash64 seed for the `cch` attestation token.
const CCH_XXH64_SEED: u64 = 0x4d659218e32a3268;

fn xxh64_round(acc: u64, lane: u64) -> u64 {
    acc.wrapping_add(lane.wrapping_mul(XXH64_PRIME2))
        .rotate_left(31)
        .wrapping_mul(XXH64_PRIME1)
}

fn xxh64_merge_round(acc: u64, value: u64) -> u64 {
    (acc ^ xxh64_round(0, value))
        .wrapping_mul(XXH64_PRIME1)
        .wrapping_add(XXH64_PRIME4)
}

fn xxh64_avalanche(mut h: u64) -> u64 {
    h ^= h >> 33;
    h = h.wrapping_mul(XXH64_PRIME2);
    h ^= h >> 29;
    h = h.wrapping_mul(XXH64_PRIME3);
    h ^= h >> 32;
    h
}

// Every caller of the two lane readers has checked that the lane lies within the buffer, so
// the zero is never read.
fn read_u32_le(buffer: &[u8], offset: usize) -> u64 {
    buffer
        .get(offset..offset + 4)
        .and_then(|lane| <[u8; 4]>::try_from(lane).ok())
        .map_or(0, |lane| u64::from(u32::from_le_bytes(lane)))
}

fn read_u64_le(buffer: &[u8], offset: usize) -> u64 {
    buffer
        .get(offset..offset + 8)
        .and_then(|lane| <[u8; 8]>::try_from(lane).ok())
        .map_or(0, u64::from_le_bytes)
}

fn xxh64(input: &[u8], seed: u64) -> u64 {
    let len = input.len();
    let mut p = 0usize;
    let mut h64: u64;

    if len >= 32 {
        let mut v1 = seed.wrapping_add(XXH64_PRIME1).wrapping_add(XXH64_PRIME2);
        let mut v2 = seed.wrapping_add(XXH64_PRIME2);
        let mut v3 = seed;
        let mut v4 = seed.wrapping_sub(XXH64_PRIME1);

        let limit = len - 32;
        while p <= limit {
            v1 = xxh64_round(v1, read_u64_le(input, p));
            p += 8;
            v2 = xxh64_round(v2, read_u64_le(input, p));
            p += 8;
            v3 = xxh64_round(v3, read_u64_le(input, p));
            p += 8;
            v4 = xxh64_round(v4, read_u64_le(input, p));
            p += 8;
        }

        h64 = v1
            .rotate_left(1)
            .wrapping_add(v2.rotate_left(7))
            .wrapping_add(v3.rotate_left(12))
            .wrapping_add(v4.rotate_left(18));
        h64 = xxh64_merge_round(h64, v1);
        h64 = xxh64_merge_round(h64, v2);
        h64 = xxh64_merge_round(h64, v3);
        h64 = xxh64_merge_round(h64, v4);
    } else {
        h64 = seed.wrapping_add(XXH64_PRIME5);
    }

    h64 = h64.wrapping_add(len as u64);

    while p + 8 <= len {
        let k1 = xxh64_round(0, read_u64_le(input, p));
        p += 8;
        h64 ^= k1;
        h64 = h64
            .rotate_left(27)
            .wrapping_mul(XXH64_PRIME1)
            .wrapping_add(XXH64_PRIME4);
    }

    if p + 4 <= len {
        h64 ^= read_u32_le(input, p).wrapping_mul(XXH64_PRIME1);
        p += 4;
        h64 = h64
            .rotate_left(23)
            .wrapping_mul(XXH64_PRIME2)
            .wrapping_add(XXH64_PRIME3);
    }

    for &byte in input.iter().skip(p) {
        h64 ^= u64::from(byte).wrapping_mul(XXH64_PRIME5);
        h64 = h64.rotate_left(11).wrapping_mul(XXH64_PRIME1);
    }

    xxh64_avalanche(h64)
}

/// Builds the byte sequence the `cch` is hashed over: a copy of the body (carrying the `cch=00000`
/// placeholder) with the `model` value emptied and `max_tokens`, `fallbacks`, and
/// `fallback_credit_token` removed along with their separating comma.
fn filtered_preimage(body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(body.len());
    let mut i = 0;

    while let Some(&byte) = body.get(i) {
        if let Some((next, replacement, trim_prev_comma)) = filter_edit(body, i) {
            if trim_prev_comma && out.last() == Some(&b',') {
                out.pop();
            }
            out.extend_from_slice(replacement);
            i = next;
        } else {
            out.push(byte);
            i += 1;
        }
    }

    out
}

/// If a field to strip/normalize starts at `i`, returns `(next_index, replacement_bytes,
/// trim_preceding_comma)`. `trim_preceding_comma` removes a now-dangling comma left before a
/// deleted field that had no trailing comma of its own.
fn filter_edit(body: &[u8], i: usize) -> Option<(usize, &'static [u8], bool)> {
    const MODEL: &[u8] = b"\"model\":\"";
    const MODEL_EMPTY: &[u8] = b"\"model\":\"\"";
    const MAX_TOKENS: &[u8] = b"\"max_tokens\":";
    const FALLBACKS: &[u8] = b"\"fallbacks\":[";
    const FALLBACK_TOKEN: &[u8] = b"\"fallback_credit_token\":\"";

    let rest = body.get(i..)?;
    if rest.starts_with(MODEL) {
        let end = json_string_end(body, i + MODEL.len())?;
        return Some((end + 1, MODEL_EMPTY, false));
    }

    if rest.starts_with(MAX_TOKENS) {
        let start = i + MAX_TOKENS.len();
        let end = digits_end(body, start);
        return (end > start).then(|| skip_field(body, i, end));
    }

    if rest.starts_with(FALLBACKS) {
        let array_start = i + FALLBACKS.len() - 1;
        let end = json_array_end(body, array_start)?;
        return Some(skip_field(body, i, end + 1));
    }

    if rest.starts_with(FALLBACK_TOKEN) {
        let end = json_string_end(body, i + FALLBACK_TOKEN.len())?;
        return Some(skip_field(body, i, end + 1));
    }

    None
}

/// Computes the edit that deletes the field spanning `start..end`, consuming a trailing comma if
/// present, otherwise signaling that a preceding comma must be trimmed.
fn skip_field(body: &[u8], start: usize, end: usize) -> (usize, &'static [u8], bool) {
    if body.get(end) == Some(&b',') {
        (end + 1, b"", false)
    } else {
        (end, b"", start > 0 && body.get(start - 1) == Some(&b','))
    }
}

/// Index of the closing quote of a JSON string whose contents start at `i` (handles `\\` escapes).
fn json_string_end(body: &[u8], mut i: usize) -> Option<usize> {
    while let Some(&byte) = body.get(i) {
        match byte {
            b'\\' => i += 2,
            b'"' => return Some(i),
            _ => i += 1,
        }
    }
    None
}

/// Index of the closing bracket of a JSON array whose opening `[` is at `i`.
fn json_array_end(body: &[u8], mut i: usize) -> Option<usize> {
    let mut depth = 0usize;

    while let Some(&byte) = body.get(i) {
        match byte {
            b'"' => i = json_string_end(body, i + 1)? + 1,
            b'[' => {
                depth += 1;
                i += 1;
            }
            b']' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(i);
                }
                i += 1;
            }
            _ => i += 1,
        }
    }

    None
}

/// Index just past a run of ASCII digits starting at `i`.
fn digits_end(body: &[u8], mut i: usize) -> usize {
    while body.get(i).is_some_and(u8::is_ascii_digit) {
        i += 1;
    }
    i
}

/// Byte index just past the colon of the request body's *top-level* `"system"` key.
///
/// The scan is structural rather than a substring search: it tracks string boundaries (with
/// backslash escapes) and brace/bracket depth, and only considers a quoted token a key when it sits
/// at the root object's own level and is followed by a colon. Anything inside a message is
/// therefore invisible to it.
///
/// That is the whole point. The body puts `messages` ahead of `system`, matching Claude Code's key
/// order, so a conversation that quotes a billing header (which is exactly what a session about
/// this code does) would otherwise let a message win the search and take the attestation with it.
fn top_level_system_value(body: &[u8]) -> Option<usize> {
    let mut i = body.iter().position(|byte| !byte.is_ascii_whitespace())?;
    if body.get(i) != Some(&b'{') {
        return None;
    }
    i += 1;

    let mut depth = 0usize;
    while let Some(&byte) = body.get(i) {
        match byte {
            b'"' => {
                let end = json_string_end(body, i + 1)?;
                if depth == 0 {
                    let mut after = end + 1;
                    while body.get(after).is_some_and(u8::is_ascii_whitespace) {
                        after += 1;
                    }
                    if body.get(after) == Some(&b':')
                        && body.get(i + 1..end) == Some(b"system".as_slice())
                    {
                        return Some(after + 1);
                    }
                }
                i = end + 1;
            }
            b'{' | b'[' => {
                depth += 1;
                i += 1;
            }
            b'}' | b']' => {
                // Depth 0 here is the root object's own closing brace: no top-level `system`.
                depth = depth.checked_sub(1)?;
                i += 1;
            }
            _ => i += 1,
        }
    }

    None
}

/// Replaces the `cch=00000` placeholder with the attestation token. The search starts at the
/// top-level `system` array so no message can supply the match; the hash is taken over
/// [`filtered_preimage`] of the body.
pub(super) fn patch_request_body(body_json: &str) -> Result<String> {
    const BILLING_PREFIX: &str = "x-anthropic-billing-header:";
    const PLACEHOLDER: &str = "cch=00000";

    let system_start = top_level_system_value(body_json.as_bytes())
        .ok_or_else(|| MekaError::Provider("no top-level system array in request body".into()))?;

    let billing_start = body_json[system_start..]
        .find(BILLING_PREFIX)
        .map(|relative| system_start + relative)
        .ok_or_else(|| {
            MekaError::Provider("x-anthropic-billing-header not found in request body".into())
        })?;

    let index = body_json[billing_start..]
        .find(PLACEHOLDER)
        .map(|relative| billing_start + relative)
        .ok_or_else(|| {
            MekaError::Provider(
                "cch=00000 attestation placeholder not found in billing header".into(),
            )
        })?;

    let preimage = filtered_preimage(body_json.as_bytes());
    let digest = xxh64(&preimage, CCH_XXH64_SEED);
    let token = format!("{:05x}", digest & 0xfffff);

    let mut patched = String::with_capacity(body_json.len());
    patched.push_str(&body_json[..index + 4]); // up to and including "cch="
    patched.push_str(&token);
    patched.push_str(&body_json[index + 9..]); // skip past "00000"
    Ok(patched)
}

/// Builds the User-Agent string matching claude-code's format.
fn claude_user_agent() -> String {
    format!("claude-cli/{CC_VERSION} (external, {CC_ENTRYPOINT})")
}

/// Stainless SDK / runtime versions. Must match the release corresponding to `CC_VERSION`. Values
/// verified against wire captures of real Claude Code traffic. The runtime reports as `node`
/// (Bun's Node.js compat layer) with a fixed version string.
const STAINLESS_RUNTIME: &str = "node";
const STAINLESS_RUNTIME_VERSION: &str = "v26.12.1";
const STAINLESS_SDK_VERSION: &str = "0.128.0";

/// Maps `std::env::consts::ARCH` to Node.js/Bun `process.arch` names.
fn stainless_arch() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "x64",
        "x86" => "ia32",
        "aarch64" => "arm64",
        "arm" => "arm",
        "s390x" => "s390x",
        "powerpc64" => "ppc64",
        other => other,
    }
}

fn stainless_os() -> &'static str {
    match std::env::consts::OS {
        "macos" => "MacOS",
        "windows" => "Windows",
        "linux" => "Linux",
        "freebsd" => "FreeBSD",
        other => other,
    }
}

/// Applies all HTTP headers Claude Code sends, in the order it sends them.
///
/// The order is not cosmetic: HTTP/2 preserves it, so it is as much a client signature as the
/// values are. What the 2.1.241 through 2.1.357 wire captures show is the Stainless SDK's
/// `Headers` object serialized in a case-sensitive sort (uppercase before lowercase), then the
/// transport's own `Connection` / `Host` / `Accept-Encoding` / `Content-Length` after it.
/// `reqwest`'s `HeaderMap` iterates in insertion order, so inserting in that order reproduces it.
///
/// `attribution` adds what Claude Code says about the request itself. The account reads and the
/// token endpoint's requests are not worded here: the client makes those outside the SDK, with
/// [`AccountRead::apply_headers`] and [`apply_token_headers`].
///
/// Two parts of it are outside Meka's reach and stay different. Header *names* go out lowercased
/// (`http::HeaderName` normalizes, and HTTP/2 requires it anyway, so this is invisible on the real
/// wire), and `reqwest` places `Accept-Encoding` first because its decompression layer installs it
/// before any per-request header.
///
/// **`Connection: keep-alive` is deliberately absent, though the capture shows it.** It is one of
/// the connection-specific header fields HTTP/2 forbids (RFC 9113 §8.2.2), and a peer that receives
/// one must treat the message as malformed and reset the stream with `PROTOCOL_ERROR`. Setting it
/// here would achieve nothing either way: hyper strips it on the h2 path, silently in this build
/// (the `warn!` beside the strip is behind hyper's `tracing` feature, which nothing here enables
/// and which needs a `--cfg hyper_unstable_tracing` besides), so it never goes on the wire.
/// Whatever made the capture show it is a property of how the capture was taken rather than of
/// what this endpoint receives, so do not re-add it by diffing against that capture.
pub(super) fn apply_headers(
    request: reqwest::RequestBuilder,
    auth_header_name: &str,
    auth_header_value: &str,
    session_id: &str,
    betas: Option<&str>,
    attribution: &crate::Attribution,
) -> reqwest::RequestBuilder {
    let mut request = request
        .header("Accept", "application/json")
        // From the SDK's `authHeaders()`.
        .header(auth_header_name, auth_header_value)
        // From the SDK's `bodyHeaders()`.
        .header("Content-Type", "application/json")
        .header("User-Agent", claude_user_agent())
        // From Claude Code's `defaultHeaders()`.
        .header("X-Claude-Code-Session-Id", session_id)
        .header("X-Stainless-Arch", stainless_arch())
        .header("X-Stainless-Lang", "js")
        .header("X-Stainless-OS", stainless_os())
        .header("X-Stainless-Package-Version", STAINLESS_SDK_VERSION)
        .header("X-Stainless-Retry-Count", "0")
        .header("X-Stainless-Runtime", STAINLESS_RUNTIME)
        .header("X-Stainless-Runtime-Version", STAINLESS_RUNTIME_VERSION)
        .header("X-Stainless-Timeout", "600");

    if let Some(betas) = betas {
        request = request.header("anthropic-beta", betas);
    }

    let request = request
        .header("anthropic-dangerous-direct-browser-access", "true")
        .header("anthropic-version", "2023-06-01")
        .header("x-app", "cli");
    apply_request_hints(request, attribution)
        // Per-request, not from an SDK helper.
        .header("x-client-request-id", Uuid::new_v4().to_string())
        .header("Accept-Encoding", SDK_ACCEPT_ENCODING)
}

/// The encodings Claude Code 2.1.357's API client offers on a completion, each one the client
/// Meka builds decodes: an answer in an encoding a request offered and its client cannot read is
/// a reply lost.
pub(super) const SDK_ACCEPT_ENCODING: &str = "gzip, deflate, br, zstd";

/// What Claude Code 2.1.357's HTTP library puts on every request made through it, the token
/// endpoint's and the account reads': the library's own `Accept` and the encodings it decodes.
/// These go through axios over the Node HTTP adapter, not through the Stainless SDK a completion
/// uses, so they carry none of [`apply_headers`]' set (2.1.357 token capture).
const HTTP_LIBRARY_ACCEPT: &str = "application/json, text/plain, */*";
/// The library's `gzip, compress, deflate, br` less `compress`, which Meka does not decode: an
/// answer in an encoding the request offered and the client cannot read is a granted token lost.
pub(super) const HTTP_LIBRARY_ACCEPT_ENCODING: &str = "gzip, deflate, br";
/// The user agent of that library, which Claude Code 2.1.357 leaves on the requests to its token
/// endpoint and replaces on every other. Moves with the client, like the Stainless versions.
const HTTP_LIBRARY_USER_AGENT: &str = "axios/1.15.2";

/// The headers Claude Code 2.1.357 sends to its token endpoint, on a login's code exchange and on
/// a refresh alike, in its order.
pub fn apply_token_headers(request: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
    request
        .header("Accept", HTTP_LIBRARY_ACCEPT)
        .header("Content-Type", "application/json")
        .header("User-Agent", HTTP_LIBRARY_USER_AGENT)
        .header("Accept-Encoding", HTTP_LIBRARY_ACCEPT_ENCODING)
}

/// A refresh's body, in Claude Code 2.1.357's key order.
#[derive(serde::Serialize)]
pub(super) struct RefreshRequest<'a> {
    pub(super) grant_type: &'static str,
    pub(super) refresh_token: &'a str,
    pub(super) client_id: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) scope: Option<&'a str>,
}

/// An account read Claude Code 2.1.357 makes, each with the headers its capture shows: the client
/// words the four differently, and none of them as it words a completion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AccountRead {
    /// The usage windows, which the client reads for `/usage`.
    Usage,
    /// The account's profile, which the client reads at a login.
    Profile,
    /// The account's role in its organization, which the client reads at a login.
    Roles,
    /// The day the organization first used Claude Code.
    FirstTokenDate,
}

impl AccountRead {
    /// The read's path under the API's origin.
    pub(super) const fn path(self) -> &'static str {
        match self {
            Self::Usage => "/api/oauth/usage",
            Self::Profile => "/api/oauth/profile",
            Self::Roles => "/api/oauth/claude_cli/roles",
            Self::FirstTokenDate => "/api/organization/claude_code_first_token_date",
        }
    }

    /// The read's headers, in the client's order. Two reads name the CLI as a completion does and
    /// carry the OAuth beta; the two a login makes name the product alone and carry none, and the
    /// profile's asks past any cache. A `Content-Type` goes where the client sends one, though no
    /// read has a body.
    pub(super) fn apply_headers(
        self,
        request: reqwest::RequestBuilder,
        authorization: &str,
    ) -> reqwest::RequestBuilder {
        let mut request = request.header("Accept", HTTP_LIBRARY_ACCEPT);
        if matches!(self, Self::Usage | Self::Profile) {
            request = request.header("Content-Type", "application/json");
        }
        let user_agent = match self {
            Self::Usage | Self::FirstTokenDate => claude_user_agent(),
            Self::Profile | Self::Roles => format!("claude-code/{CC_VERSION}"),
        };
        let request = request
            .header("User-Agent", user_agent)
            .header("Authorization", authorization);
        let request = match self {
            Self::Usage | Self::FirstTokenDate => {
                request.header("anthropic-beta", "oauth-2025-04-20")
            }
            Self::Profile => request.header("Cache-Control", "no-cache"),
            Self::Roles => request,
        };
        request.header("Accept-Encoding", HTTP_LIBRARY_ACCEPT_ENCODING)
    }
}

/// The headers Claude Code 2.1.357 adds about the request itself, in the sorted position the
/// captures show them: `x-cc-*`, then `x-claude-1p-request-class`, then `x-claude-code-*`, each
/// group alphabetical. Two facts go out twice because Claude Code keeps a first-party name and a
/// gateway-hint name for each and sends both to Anthropic.
///
/// A worker's requests name the worker by id, and a nested worker's name its spawner too, the way
/// Claude Code's sub-agent context does on every request the sub-agent makes. A worker's turn
/// names its agent type as `general-purpose`: an `Agent` call with no custom agent definition
/// runs Claude Code's built-in general-purpose agent, which is what a Meka worker is (2.1.284
/// sub-agent capture). Its compaction names no type, the way Claude Code's `compact` query
/// source has none.
///
/// Since 2.1.284 the prompt id goes out as a header as well as in the billing header, on every
/// request that has one: a turn's, and a worker's, whose client is built with the prompt id it
/// inherited; a compaction has none and sends none.
///
/// Since 2.1.322 every request names the tools its session has called; see
/// [`render_tools_used`].
///
/// Since 2.1.334 every classified request carries its class under a first-party name too; see
/// [`crate::Attribution::first_party_request_class`].
fn apply_request_hints(
    mut request: reqwest::RequestBuilder,
    attribution: &crate::Attribution,
) -> reqwest::RequestBuilder {
    if let Some(kind) = attribution.compaction {
        request = request.header("x-cc-compaction-request", kind.name());
    }
    if let Some(kind) = attribution.context_compacted {
        request = request.header("x-cc-context-compacted", kind.name());
    }
    if let Some(class) = attribution.first_party_request_class() {
        request = request.header("x-claude-1p-request-class", class);
    }
    if let Some(worker) = &attribution.worker {
        request = request.header("x-claude-code-agent-id", worker.agent_id.as_str());
        if attribution.compaction.is_none() {
            request = request.header("x-claude-code-agent-type", "general-purpose");
        }
    }
    if let Some(kind) = attribution.compaction {
        request = request.header("x-claude-code-compaction", kind.name());
    }
    if let Some(kind) = attribution.context_compacted {
        request = request.header("x-claude-code-context-compacted", kind.name());
    }
    if let Some(parent) = attribution
        .worker
        .as_ref()
        .and_then(|worker| worker.parent_agent_id.as_deref())
    {
        request = request.header("x-claude-code-parent-agent-id", parent);
    }
    if let Some(durations) = render_tool_durations(&attribution.previous_tool_durations) {
        request = request.header("x-claude-code-prev-tool-durations", durations);
    }
    if let Some(prompt_id) = attribution.prompt_id {
        request = request.header("x-claude-code-prompt-id", prompt_id.to_string());
    }
    if let Some(class) = attribution.request_class() {
        request = request.header("x-claude-code-request-class", class);
    }
    request.header(
        "x-claude-code-sandy-plover",
        render_tools_used(&attribution.tools_used),
    )
}

#[cfg(test)]
mod tests;
