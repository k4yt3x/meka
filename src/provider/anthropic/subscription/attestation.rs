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

use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::{
    conversation::{ContentBlock, Message, Role},
    error::{MekaError, Result},
};

/// Claude Code version whose wire this module mirrors. A bump is verified against a capture of
/// the real client first, because the server rejects a version too old for a new model.
pub(super) const CC_VERSION: &str = "2.1.322";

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
/// 2.1.322, verified against wire captures): `cch`, then `cc_workload`, `cc_is_subagent`,
/// `cc_prev_req`, `cc_prompt_id`, `cc_turn_origin`, since 2.1.284 the pair `cc_prompt_index`
/// and `cc_turn_index`, which go together or not at all, and since 2.1.322 `cc_prev_msg` and the
/// pair `cc_prev_prompt_index` and `cc_prev_turn_index`, which name the response before a
/// compaction. Meka never has a workload, a gateway, a claude.ai project or a dispatch entrypoint,
/// so those segments are always absent; the rest appear exactly when their source does.
pub(super) fn generate_billing_header(
    messages: &[Message],
    attribution: &crate::provider::Attribution,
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
        "x-anthropic-billing-header: cc_version={}.{}; cc_entrypoint=cli; cch=00000;{}{}{}{}{}{}{}",
        CC_VERSION,
        compute_fingerprint_from_messages(messages),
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
const fn cc_turn_origin(source: crate::turn::TurnSource) -> Option<&'static str> {
    use crate::turn::TurnSource;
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
fn render_tool_durations(durations: &[crate::provider::ToolDuration]) -> Option<String> {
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

/// `x-claude-code-sandy-plover`: the tools the session has called as Claude Code 2.1.322 lists
/// them, a JSON array of `{"name":…}`, an MCP tool's with `"mcp":true`. Every name outside
/// `^[A-Za-z0-9_.:-]{1,256}$` is listed as one entry of [`UNREADABLE_TOOL_NAME`]. When the whole
/// list passes either cap, that name leads it, whether or not it is among them already, and as
/// many entries as fit follow. Claude Code moves its own built-in tools' names to the end, which
/// no name of Meka's is. A name the endpoint rejects as a tool is left out.
fn render_tools_used(tools: &[crate::stats::ToolUsed]) -> String {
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
    format!("claude-cli/{CC_VERSION} (external, cli)")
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
/// values are. What the 2.1.241 through 2.1.322 wire captures show is the Stainless SDK's
/// `Headers` object serialized in a case-sensitive sort (uppercase before lowercase), then the
/// transport's own `Connection` / `Host` / `Accept-Encoding` / `Content-Length` after it.
/// `reqwest`'s `HeaderMap` iterates in insertion order, so inserting in that order reproduces it.
///
/// `attribution` adds what Claude Code says about the request itself; the OAuth account
/// endpoints pass `None`, since a GET there has no request to classify.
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
    attribution: Option<&crate::provider::Attribution>,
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

    let mut request = request
        .header("anthropic-dangerous-direct-browser-access", "true")
        .header("anthropic-version", "2023-06-01")
        .header("x-app", "cli");
    if let Some(attribution) = attribution {
        request = apply_request_hints(request, attribution);
    }
    request
        // Per-request, not from an SDK helper.
        .header("x-client-request-id", Uuid::new_v4().to_string())
        .header("Accept-Encoding", "gzip, deflate, br, zstd")
}

/// The headers Claude Code 2.1.322 adds about the request itself, in the sorted position the
/// captures show them: `x-cc-*` ahead of `x-claude-code-*`, each group alphabetical. Two facts
/// go out twice because Claude Code keeps a first-party name and a gateway-hint name for each
/// and sends both to Anthropic.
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
fn apply_request_hints(
    mut request: reqwest::RequestBuilder,
    attribution: &crate::provider::Attribution,
) -> reqwest::RequestBuilder {
    if let Some(kind) = attribution.compaction {
        request = request.header("x-cc-compaction-request", kind.name());
    }
    if let Some(kind) = attribution.context_compacted {
        request = request.header("x-cc-context-compacted", kind.name());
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
mod tests {
    use super::*;

    #[test]
    fn compute_fingerprint_from_messages_matches_manual() {
        let messages = vec![Message::user("hello world, this is a test message!")];
        let from_messages = compute_fingerprint_from_messages(&messages);
        let first_text = extract_first_user_message_text(&messages);
        let manual = compute_fingerprint(&first_text, CC_VERSION);
        assert_eq!(from_messages, manual);
    }

    #[test]
    fn fingerprint_known_values() {
        let fingerprint = compute_fingerprint("hello", CC_VERSION);
        assert_eq!(fingerprint.len(), 3);
        assert!(fingerprint.chars().all(|c| c.is_ascii_hexdigit()));

        let fingerprint2 = compute_fingerprint("hello", CC_VERSION);
        assert_eq!(fingerprint, fingerprint2);

        let fingerprint3 = compute_fingerprint("this is a longer test message!!", CC_VERSION);
        assert_ne!(fingerprint, fingerprint3);
    }

    #[test]
    fn fingerprint_empty_message() {
        let fingerprint = compute_fingerprint("", CC_VERSION);
        assert_eq!(fingerprint.len(), 3);
        assert!(fingerprint.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn the_first_user_message_text_skips_assistant_and_non_text_blocks() {
        let messages = vec![
            Message {
                role: Role::Assistant,
                content: vec![ContentBlock::Text {
                    text: "assistant text".to_string(),
                    provider_fields: None,
                }],
                provider_fields: None,
            },
            Message::user("user text"),
        ];
        assert_eq!(extract_first_user_message_text(&messages), "user text");

        let empty: Vec<Message> = vec![];
        assert_eq!(extract_first_user_message_text(&empty), "");
    }

    /// A session opened on an inbox item has no typed words: its first text is what the model
    /// read, so the fingerprint holds still once words follow rather than moving to them.
    #[test]
    fn the_first_user_message_text_is_what_the_model_read_whoever_wrote_it() {
        let opened_on_an_item = vec![
            Message {
                role: Role::User,
                content: vec![
                    ContentBlock::TurnContext {
                        text: "<context/>".to_string(),
                    },
                    ContentBlock::Inbox {
                        item_id: None,
                        class: None,
                        source: Some("a client".to_string()),
                        body: "hello".to_string(),
                        text: "[Message from a client, arrived now]\nhello".to_string(),
                    },
                ],
                provider_fields: None,
            },
            Message::user("typed later"),
        ];
        assert_eq!(
            extract_first_user_message_text(&opened_on_an_item),
            "[Message from a client, arrived now]\nhello"
        );
    }

    #[test]
    fn fingerprint_boundary_length_messages() {
        let fp5 = compute_fingerprint("abcde", CC_VERSION);
        assert_eq!(fp5.len(), 3);

        let fp8 = compute_fingerprint("abcdefgh", CC_VERSION);
        assert_eq!(fp8.len(), 3);

        let fp21 = compute_fingerprint("abcdefghijklmnopqrstu", CC_VERSION);
        assert_eq!(fp21.len(), 3);

        assert_ne!(fp5, fp8);
        assert_ne!(fp8, fp21);
    }

    #[test]
    fn fingerprint_short_message_all_fallback() {
        let fp_short = compute_fingerprint("abc", CC_VERSION);
        let fp_empty = compute_fingerprint("", CC_VERSION);
        assert_eq!(fp_short, fp_empty);
    }

    #[test]
    fn fingerprint_multibyte_chars() {
        let message = "日本語のテスト文字列を使ったメッセージです！！！";
        assert!(message.chars().count() > 20);
        let fp = compute_fingerprint(message, CC_VERSION);
        assert_eq!(fp.len(), 3);
        assert!(fp.chars().all(|c| c.is_ascii_hexdigit()));

        assert_eq!(message.chars().nth(4), Some('テ'));
        assert_eq!(message.chars().nth(7), Some('文'));
        assert_eq!(message.chars().nth(20), Some('す'));
    }

    #[test]
    fn fingerprint_different_version() {
        let fp_a = compute_fingerprint("hello", "1.0.0");
        let fp_b = compute_fingerprint("hello", "2.0.0");
        assert_eq!(fp_a.len(), 3);
        assert_eq!(fp_b.len(), 3);
        assert_ne!(fp_a, fp_b);
    }

    /// After a compaction the first user message is the summary, which the fingerprint reads as
    /// the model reads it.
    #[test]
    fn the_fingerprint_reads_a_compaction_s_summary() {
        let summary = Message {
            role: Role::User,
            content: vec![ContentBlock::Summary {
                text: "[Conversation summary from session compaction]\n\nwhat came".to_string(),
            }],
            provider_fields: None,
        };
        assert_eq!(
            extract_first_user_message_text(&[summary]),
            "[Conversation summary from session compaction]\n\nwhat came"
        );
    }

    #[test]
    fn extract_first_user_message_text_no_text_block() {
        use crate::conversation::ToolResultContent;
        let messages = vec![Message {
            role: Role::User,
            content: vec![ContentBlock::ToolResult {
                tool_use_id: "toolu_1".to_string(),
                content: vec![ToolResultContent::Text {
                    text: "result".to_string(),
                }],
                is_error: false,
                display: None,
            }],
            provider_fields: None,
        }];
        assert_eq!(extract_first_user_message_text(&messages), "");
    }

    #[test]
    fn extract_first_user_message_text_multiple_users() {
        let messages = vec![
            Message::user("first user message"),
            Message::user("second user message"),
        ];
        assert_eq!(
            extract_first_user_message_text(&messages),
            "first user message"
        );
    }

    #[test]
    fn extract_first_user_message_text_only_assistants() {
        let messages = vec![
            Message::assistant_text("hello"),
            Message::assistant_text("world"),
        ];
        assert_eq!(extract_first_user_message_text(&messages), "");
    }

    #[test]
    fn compute_fingerprint_from_messages_empty() {
        let empty: Vec<Message> = vec![];
        assert_eq!(
            compute_fingerprint_from_messages(&empty),
            compute_fingerprint("", CC_VERSION)
        );
    }

    #[test]
    fn compute_fingerprint_from_messages_no_user() {
        let messages = vec![Message::assistant_text("I'm an assistant")];
        assert_eq!(
            compute_fingerprint_from_messages(&messages),
            compute_fingerprint("", CC_VERSION)
        );
    }

    // All xxHash64 expected values cross-validated against Python xxhash.

    #[test]
    fn xxh64_matches_the_reference_digests_for_empty_and_abc() {
        assert_eq!(xxh64(b"", 0), 0xef46db3751d8e999);
        assert_eq!(xxh64(b"abc", 0), 0x44bc2cf5ad770999);
    }

    #[test]
    fn xxh64_claude_seed_short_body() {
        // No volatile fields, so the preimage equals the raw body; pins the seed.
        let body = r#"{"test":"cch=00000"}"#;
        let digest = xxh64(body.as_bytes(), CCH_XXH64_SEED);
        let token = format!("{:05x}", digest & 0xfffff);
        assert_eq!(token, "2f60d");
    }

    #[test]
    fn filtered_preimage_strips_volatile_fields() {
        // model emptied; max_tokens, fallbacks, fallback_credit_token removed with their commas.
        let body = br#"{"model":"claude-x","max_tokens":1024,"a":1,"fallbacks":[{"x":1}],"fallback_credit_token":"tok","b":2}"#;
        let preimage = String::from_utf8(filtered_preimage(body)).unwrap();
        assert_eq!(preimage, r#"{"model":"","a":1,"b":2}"#);
    }

    #[test]
    fn patch_request_body_realistic() {
        let body = concat!(
            r#"{"system":[{"type":"text","text":"x-anthropic-billing-header: "#,
            r#"cc_version=2.1.185.abc; cc_entrypoint=cli; cch=00000;"}],"model""#,
            r#":"claude-opus-4-20250514","max_tokens":1024,"messages":[{"role""#,
            r#":"user","content":"hi"}]}"#,
        );

        let patched = patch_request_body(body).unwrap();
        assert!(patched.contains("cch=16a13;"), "got: {patched}");
        assert!(!patched.contains("cch=00000"));
    }

    #[test]
    fn xxh64_one_byte() {
        assert_eq!(xxh64(b"x", 0), 0x5c80c09683041123);
    }

    #[test]
    fn xxh64_three_bytes() {
        assert_eq!(xxh64(b"abc", 0), 0x44bc2cf5ad770999);
    }

    #[test]
    fn xxh64_four_bytes() {
        assert_eq!(xxh64(b"abcd", 0), 0xde0327b0d25d92cc);
    }

    #[test]
    fn xxh64_seven_bytes() {
        assert_eq!(xxh64(b"abcdefg", 0), 0x1860940e2902822d);
    }

    #[test]
    fn xxh64_eight_bytes() {
        assert_eq!(xxh64(b"abcdefgh", 0), 0x3ad351775b4634b7);
    }

    #[test]
    fn xxh64_sixteen_bytes() {
        assert_eq!(xxh64(b"abcdefghijklmnop", 0), 0x71ce8137ca2dd53d);
    }

    #[test]
    fn xxh64_thirty_one_bytes() {
        let input = b"abcdefghijklmnopqrstuvwxyz01234";
        assert_eq!(input.len(), 31);
        assert_eq!(xxh64(input, 0), 0x16058c7b947da137);
    }

    #[test]
    fn xxh64_thirty_two_bytes() {
        let input = b"abcdefghijklmnopqrstuvwxyz012345";
        assert_eq!(input.len(), 32);
        assert_eq!(xxh64(input, 0), 0xbf2cd639b4143b80);
    }

    #[test]
    fn xxh64_with_nonzero_seed() {
        let input = b"hello world";
        let h0 = xxh64(input, 0);
        let h1 = xxh64(input, 1);
        let h_claude = xxh64(input, CCH_XXH64_SEED);
        assert_ne!(h0, h1);
        assert_ne!(h0, h_claude);
        assert_ne!(h1, h_claude);
    }

    /// The 2.1.322 capture's first request after `/compact`: the response before it follows the
    /// turn's own position, and a message id outside Claude Code's pattern leaves its segment out
    /// while the position still goes.
    #[test]
    fn the_billing_header_names_the_response_before_a_compaction_last() {
        let prompt_id = Uuid::new_v4();
        let attribution = |message_id: Option<&str>| {
            let main_thread = crate::provider::MainThreadResponses::default();
            *crate::sync::lock(&main_thread.before_compaction) =
                message_id.map(|message_id| crate::provider::MainResponse {
                    message_id: Some(message_id.to_string()),
                    turn_position: Some(crate::stats::TurnPosition {
                        prompt_index: 2,
                        turn_index: 2,
                    }),
                });
            crate::provider::Attribution {
                prompt_id: Some(prompt_id),
                turn_origin: Some(crate::turn::TurnSource::Client),
                turn_position: Some(crate::stats::TurnPosition {
                    prompt_index: 3,
                    turn_index: 3,
                }),
                main_thread: Some(main_thread),
                ..Default::default()
            }
        };
        let header = generate_billing_header(
            &[Message::user("hello")],
            &attribution(Some("msg_01Fake003")),
        );
        let expected_tail = format!(
            " cc_prompt_id={prompt_id}; cc_turn_origin=human; cc_prompt_index=3; cc_turn_index=3; \
             cc_prev_msg=msg_01Fake003; cc_prev_prompt_index=2; cc_prev_turn_index=2;"
        );
        assert!(header.ends_with(&expected_tail), "{header}");
        let header =
            generate_billing_header(&[Message::user("hello")], &attribution(Some("msg_01-dash")));
        assert!(!header.contains("cc_prev_msg"), "{header}");
        assert!(
            header.ends_with(" cc_prev_prompt_index=2; cc_prev_turn_index=2;"),
            "{header}"
        );
        let header = generate_billing_header(&[Message::user("hello")], &attribution(None));
        assert!(!header.contains("cc_prev_"), "{header}");
    }

    #[test]
    fn the_billing_header_names_the_turn_origin_after_the_prompt_id() {
        let previous = crate::provider::PreviousRequestSlot::default();
        *crate::sync::lock(&previous) = Some("req_011abc".to_string());
        let prompt_id = Uuid::new_v4();
        let attribution = crate::provider::Attribution {
            worker: Some(crate::provider::WorkerIdentity::for_test()),
            prompt_id: Some(prompt_id),
            previous_request: Some(previous),
            turn_origin: Some(crate::turn::TurnSource::Schedule),
            turn_position: Some(crate::stats::TurnPosition {
                prompt_index: 2,
                turn_index: 3,
            }),
            ..Default::default()
        };
        let header = generate_billing_header(&[Message::user("hello")], &attribution);
        let expected_tail = format!(
            " cc_is_subagent=true; cc_prev_req=req_011abc; cc_prompt_id={prompt_id}; \
             cc_turn_origin=scheduled; cc_prompt_index=2; cc_turn_index=3;"
        );
        assert!(header.ends_with(&expected_tail), "{header}");
        // A turn of a session that numbers nothing reports the origin and no
        // position: the pair goes together or not at all.
        let unstamped = crate::provider::Attribution {
            turn_origin: Some(crate::turn::TurnSource::Client),
            ..Default::default()
        };
        let header = generate_billing_header(&[Message::user("hello")], &unstamped);
        assert!(
            header.ends_with("cch=00000; cc_turn_origin=human;"),
            "{header}"
        );
        // A compaction reports neither a prompt nor an origin.
        let compaction = crate::provider::Attribution {
            compaction: Some(crate::provider::CompactionKind::Auto),
            ..Default::default()
        };
        let header = generate_billing_header(&[Message::user("hello")], &compaction);
        assert!(header.ends_with("cch=00000;"), "{header}");
    }

    #[test]
    fn tool_durations_render_in_dispatch_order_with_encoded_names_and_caps() {
        use std::time::Duration;

        let duration = |name: &str, millis: u64| crate::provider::ToolDuration {
            name: name.to_string(),
            elapsed: Duration::from_millis(millis),
        };
        assert_eq!(render_tool_durations(&[]), None);
        assert_eq!(
            render_tool_durations(&[
                duration("file_read", 13),
                duration("mcp__x__a b;c=d,e%é", 1500),
            ])
            .as_deref(),
            Some("file_read=13;mcp__x__a%20b%3Bc%3Dd%2Ce%25%C3%A9=1500")
        );
        // Whole entries, in order, until the entry cap or the character cap is reached.
        let many: Vec<_> = (0..40).map(|i| duration(&format!("t{i}"), i)).collect();
        let rendered = render_tool_durations(&many).unwrap();
        assert_eq!(rendered.split(';').count(), TOOL_DURATIONS_MAX_ENTRIES);
        assert!(rendered.starts_with("t0=0;t1=1;"), "{rendered}");
        let long: Vec<_> = (0..4).map(|i| duration(&"n".repeat(2000), i)).collect();
        let rendered = render_tool_durations(&long).unwrap();
        assert_eq!(rendered.split(';').count(), 2, "{}", rendered.len());
        assert!(rendered.len() <= TOOL_DURATIONS_MAX_CHARS);
    }

    /// A worker's turn is the built-in general-purpose agent, the type an `Agent` call without a
    /// custom definition runs and the one the 2.1.284 sub-agent capture names.
    #[test]
    fn a_workers_turn_names_the_general_purpose_agent_type() {
        let worker = crate::provider::Attribution {
            worker: Some(crate::provider::WorkerIdentity {
                agent_id: "ad90b2c445429009b".to_string(),
                parent_agent_id: None,
            }),
            previous_message: Some(crate::provider::PreviousMessageSlot::default()),
            ..Default::default()
        };
        let request = apply_headers(
            reqwest::Client::new().post("http://127.0.0.1:9/v1/messages"),
            "Authorization",
            "Bearer x",
            "session",
            None,
            Some(&worker),
        )
        .build()
        .unwrap();
        let header = |name: &str| request.headers().get(name).and_then(|v| v.to_str().ok());
        assert_eq!(header("x-claude-code-agent-type"), Some("general-purpose"));
        assert_eq!(header("x-claude-code-agent-id"), Some("ad90b2c445429009b"));
        assert_eq!(header("x-claude-code-parent-agent-id"), None);
    }

    /// The request hints sit where Claude Code's sorted headers put them: after `x-app`, ahead of
    /// `x-client-request-id`, `x-cc-*` before `x-claude-code-*`, each group alphabetical.
    #[test]
    fn request_hints_sit_between_x_app_and_the_client_request_id() {
        let names_after_x_app = |attribution: crate::provider::Attribution| -> Vec<String> {
            let request = apply_headers(
                reqwest::Client::new().post("http://127.0.0.1:9/v1/messages"),
                "Authorization",
                "Bearer x",
                "session",
                Some("oauth-2025-04-20"),
                Some(&attribution),
            )
            .build()
            .unwrap();
            request
                .headers()
                .keys()
                .map(|name| name.as_str().to_string())
                .skip_while(|name| name != "x-app")
                .skip(1)
                .take_while(|name| name != "accept-encoding")
                .collect()
        };
        let slot = crate::provider::PreviousMessageSlot::default();
        let turn = crate::provider::Attribution {
            prompt_id: Some(Uuid::new_v4()),
            previous_message: Some(slot),
            context_compacted: Some(crate::provider::CompactionKind::Auto),
            previous_tool_durations: vec![crate::provider::ToolDuration {
                name: "file_read".to_string(),
                elapsed: std::time::Duration::from_millis(3),
            }],
            ..Default::default()
        };
        assert_eq!(names_after_x_app(turn), vec![
            "x-cc-context-compacted",
            "x-claude-code-context-compacted",
            "x-claude-code-prev-tool-durations",
            "x-claude-code-prompt-id",
            "x-claude-code-request-class",
            "x-claude-code-sandy-plover",
            "x-client-request-id",
        ]);
        let compaction = crate::provider::Attribution {
            worker: Some(crate::provider::WorkerIdentity::for_test()),
            compaction: Some(crate::provider::CompactionKind::Manual),
            ..Default::default()
        };
        assert_eq!(names_after_x_app(compaction), vec![
            "x-cc-compaction-request",
            "x-claude-code-agent-id",
            "x-claude-code-compaction",
            "x-claude-code-request-class",
            "x-claude-code-sandy-plover",
            "x-client-request-id",
        ]);
        let worker = crate::provider::Attribution {
            worker: Some(crate::provider::WorkerIdentity::for_test()),
            prompt_id: Some(Uuid::new_v4()),
            previous_message: Some(crate::provider::PreviousMessageSlot::default()),
            ..Default::default()
        };
        assert_eq!(names_after_x_app(worker.clone()), vec![
            "x-claude-code-agent-id",
            "x-claude-code-agent-type",
            "x-claude-code-prompt-id",
            "x-claude-code-request-class",
            "x-claude-code-sandy-plover",
            "x-client-request-id",
        ]);
        // A nested worker names its spawner between the compaction facts and the durations, where
        // the 2.1.284 capture of a sub-agent's sub-agent has it.
        let nested = crate::provider::Attribution {
            worker: Some(crate::provider::WorkerIdentity {
                agent_id: "a3d59c0258d7ff7a0".to_string(),
                parent_agent_id: Some("ad90b2c445429009b".to_string()),
            }),
            previous_tool_durations: vec![crate::provider::ToolDuration {
                name: "file_read".to_string(),
                elapsed: std::time::Duration::from_millis(3),
            }],
            ..worker
        };
        assert_eq!(names_after_x_app(nested), vec![
            "x-claude-code-agent-id",
            "x-claude-code-agent-type",
            "x-claude-code-parent-agent-id",
            "x-claude-code-prev-tool-durations",
            "x-claude-code-prompt-id",
            "x-claude-code-request-class",
            "x-claude-code-sandy-plover",
            "x-client-request-id",
        ]);
        // A request that is none of those, the way a side query of no kind is, is unclassified,
        // and names the tools no conversation called.
        assert_eq!(
            names_after_x_app(crate::provider::Attribution::default()),
            vec!["x-claude-code-sandy-plover", "x-client-request-id"]
        );
    }

    /// The 2.1.322 captures: nothing called is `[]`; a built-in and an MCP tool, first call first,
    /// the MCP one marked.
    #[test]
    fn the_tools_used_header_lists_each_tool_as_the_captures_do() {
        let tool = |name: &str, mcp: bool| crate::stats::ToolUsed {
            name: name.to_string(),
            mcp,
        };
        assert_eq!(render_tools_used(&[]), "[]");
        assert_eq!(
            render_tools_used(&[
                tool("agent_spawn", false),
                tool("mcp__kvhttp__kv_probe_fetch", true)
            ]),
            r#"[{"name":"agent_spawn"},{"name":"mcp__kvhttp__kv_probe_fetch","mcp":true}]"#
        );
    }

    /// A name Claude Code's pattern refuses is listed as the unreadable name, once however many
    /// there are, and never marked as an MCP tool's.
    #[test]
    fn an_unreadable_tool_name_is_listed_once_as_the_unreadable_name() {
        let tool = |name: &str, mcp: bool| crate::stats::ToolUsed {
            name: name.to_string(),
            mcp,
        };
        assert_eq!(
            render_tools_used(&[
                tool("mcp__srv__ünïcode", true),
                tool("file_read", false),
                tool("has space", false),
                tool(&"x".repeat(257), false),
            ]),
            r#"[{"name":"unreadable-tools-used-before-summary"},{"name":"file_read"}]"#
        );
    }

    /// A tool this endpoint rejects when declared, called on another backend before a profile
    /// switch, is not named to it either.
    #[test]
    fn a_tool_the_endpoint_rejects_is_not_listed() {
        let tool = |name: &str| crate::stats::ToolUsed {
            name: name.to_string(),
            mcp: false,
        };
        assert_eq!(
            render_tools_used(&[tool("mcp_resource_read"), tool("file_read")]),
            r#"[{"name":"file_read"}]"#
        );
    }

    /// Past 64 entries, or past 7168 bytes, the list opens on the unreadable name and carries as
    /// many of the rest as fit behind it.
    #[test]
    fn a_list_past_a_cap_opens_on_the_unreadable_name() {
        let many: Vec<crate::stats::ToolUsed> = (0..65)
            .map(|index| crate::stats::ToolUsed {
                name: format!("tool_{index:02}"),
                mcp: false,
            })
            .collect();
        let rendered: Vec<serde_json::Value> =
            serde_json::from_str(&render_tools_used(&many)).expect("json");
        assert_eq!(rendered.len(), 64);
        assert_eq!(rendered[0]["name"], UNREADABLE_TOOL_NAME);
        assert_eq!(rendered[1]["name"], "tool_00");
        assert_eq!(rendered[63]["name"], "tool_62");
        assert_eq!(
            serde_json::from_str::<Vec<serde_json::Value>>(&render_tools_used(&many[..64]))
                .expect("json")
                .len(),
            64,
            "64 entries fit as they are"
        );

        let long: Vec<crate::stats::ToolUsed> = (0..40)
            .map(|index| crate::stats::ToolUsed {
                name: format!("{index:02}{}", "n".repeat(200)),
                mcp: false,
            })
            .collect();
        let rendered = render_tools_used(&long);
        assert!(rendered.len() <= TOOLS_USED_MAX_BYTES, "{}", rendered.len());
        let entries: Vec<serde_json::Value> = serde_json::from_str(&rendered).expect("json");
        assert_eq!(entries[0]["name"], UNREADABLE_TOOL_NAME);
        assert_eq!(entries[1]["name"], long[0].name.as_str());
        assert!(entries.len() < 41, "{}", entries.len());
    }

    #[test]
    fn patch_request_body_missing_billing_header() {
        let body = r#"{"system":[],"messages":[]}"#;
        let result = patch_request_body(body);
        assert!(result.is_err());
        let error_message = result.unwrap_err().to_string();
        assert!(error_message.contains("x-anthropic-billing-header not found"));
    }

    #[test]
    fn patch_request_body_billing_header_without_placeholder() {
        let body = r#"{"system":[{"type":"text","text":"x-anthropic-billing-header: cc_version=2.1.86.abc; cc_entrypoint=cli;"}]}"#;
        let result = patch_request_body(body);
        assert!(result.is_err());
        let error_message = result.unwrap_err().to_string();
        assert!(error_message.contains("cch=00000"));
    }

    #[test]
    fn claude_user_agent_format() {
        let ua = claude_user_agent();
        assert!(ua.starts_with("claude-cli/"));
        assert!(ua.contains(CC_VERSION));
        assert!(ua.ends_with("(external, cli)"));
    }

    #[test]
    fn generate_billing_header_format() {
        let messages = vec![Message::user("hello")];
        let header = generate_billing_header(&messages, &crate::provider::Attribution::default());
        assert!(header.starts_with("x-anthropic-billing-header:"));
        assert!(header.contains(&format!("cc_version={CC_VERSION}")));
        assert!(header.contains("cc_entrypoint=cli"));
        assert!(header.contains("cch=00000"));
        assert!(header.ends_with("cch=00000;"));

        // Fingerprint suffix is dynamic per first user message: different first message →
        // different suffix.
        let other = generate_billing_header(
            &[Message::user("totally different first user message text")],
            &crate::provider::Attribution::default(),
        );
        assert_ne!(header, other);
    }

    #[test]
    fn stainless_arch_returns_nonempty() {
        assert!(!stainless_arch().is_empty());
    }
}
