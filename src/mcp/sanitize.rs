//! Names crossing the MCP boundary: the server names Meka refuses, and the normalization of a
//! server name to the alphabet provider tool schemas accept. Text a server sends (descriptions,
//! progress, stderr, results) is sanitized where it enters through
//! `meka_base::text::sanitize_to_line` and its siblings, not here.

/// Reserved server names that collide with Meka internals or with the tool namespace separator.
/// Connection requests for these names are rejected.
pub(crate) const RESERVED_SERVER_NAMES: &[&str] = &["meka", "ide"];

/// Normalize a user-supplied MCP server name into the alphabet accepted as the `<server>` segment
/// of a `mcp__<server>__<tool>` tool name.
///
/// Any character outside `[A-Za-z0-9_-]` is replaced with `_`; runs of `_` are collapsed, and
/// leading/trailing `_` are trimmed. Empty results are mapped to `"mcp_server"` (the caller is
/// expected to reject that via the reserved check anyway, but this keeps the string non-empty).
pub(crate) fn normalize_server_name(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut last_underscore = false;
    for ch in input.chars() {
        let mapped = if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            ch
        } else {
            '_'
        };
        if mapped == '_' {
            if last_underscore {
                continue;
            }
            last_underscore = true;
        } else {
            last_underscore = false;
        }
        out.push(mapped);
    }
    let trimmed = out.trim_matches('_').to_string();
    if trimmed.is_empty() {
        "mcp_server".to_string()
    } else {
        trimmed
    }
}

/// Returns true when the given name is reserved (either an explicit entry in
/// [`RESERVED_SERVER_NAMES`] or starts with the `mcp_` prefix that Meka uses for internal tools).
pub(crate) fn is_reserved_server_name(name: &str) -> bool {
    if RESERVED_SERVER_NAMES
        .iter()
        .any(|r| r.eq_ignore_ascii_case(name))
    {
        return true;
    }
    name.to_ascii_lowercase().starts_with("mcp_")
}

/// Why `name` cannot name a server, when it cannot: it is empty, Meka reserves it, or a tool
/// prefix cannot carry it. One definition for every door an entry comes through, `config.toml`'s
/// and the running manager's, so a name the file takes is a name the manager takes.
pub(crate) fn validate_server_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("server name must not be empty".to_string());
    }
    if is_reserved_server_name(name) {
        return Err(format!("server name '{name}' is reserved"));
    }
    let normalized = normalize_server_name(name);
    if normalized != name {
        return Err(format!(
            "server name '{name}' has invalid characters; '{normalized}' would be accepted"
        ));
    }
    Ok(())
}

/// The one predicate asked of a file's entries before a manager is made of them, at startup and
/// on a reload: each name is one [`validate_server_name`] accepts, and none is named twice. The
/// refusal names the entry itself.
pub(crate) fn validate_server_entries(
    configs: &[meka_base::config::McpServerConfig],
) -> Result<(), String> {
    let mut seen = std::collections::HashSet::new();
    for config in configs {
        validate_server_name(&config.name)?;
        if !seen.insert(config.name.as_str()) {
            return Err(format!(
                "server '{name}' is named twice",
                name = config.name
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
