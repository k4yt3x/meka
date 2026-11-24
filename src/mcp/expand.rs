//! Environment-variable substitution for MCP server config strings.
//!
//! Supports `${VAR}` and `${VAR:-default}` syntax. Missing variables with no default leave the
//! literal `${VAR}` in place (matches the behavior of Claude Code) and accumulate a warning.
//! Applied to every string field: stdio `command`/`args`/`env` values, HTTP `url`/`headers`
//! values and `headers_helper`. A miss in a field that reaches the other side (`args`, `env`,
//! `url`, `headers`) bars the server, so a literal `${TOKEN}` is never sent to anyone; a miss in
//! `command` or `headers_helper` names a program that will not be found, and fails on its own.

use std::collections::HashMap;

use meka_base::config::{Expansion, McpServerConfig, expand_env_vars};

/// What `${VAR}` expansion could not resolve in a server's config.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct Unresolved {
    /// Every name left literal, in first-seen order.
    pub(crate) names: Vec<String>,
    /// Every reference the grammar does not accept, as written and in first-seen order; see
    /// [`meka_base::config::Expansion::malformed`].
    pub(crate) malformed: Vec<String>,
    /// Whether any of them sat in `args`, `env`, `url` or `headers`, the fields that reach the
    /// other side. A literal `Bearer ${TOKEN}` sent to a third party is a request that cannot
    /// succeed and a string the operator meant to keep in the environment; the server is refused
    /// rather than connected.
    pub(crate) in_secret_bearing_fields: bool,
}

impl Unresolved {
    /// What was left literal, for the refusal and the warning that name it.
    pub(crate) fn describe(&self) -> String {
        let mut parts = Vec::new();
        if !self.names.is_empty() {
            parts.push(format!(
                "environment variable(s) {:?} are unset",
                self.names
            ));
        }
        if !self.malformed.is_empty() {
            parts.push(format!(
                "reference(s) {:?} are not `${{VAR}}` or `${{VAR:-default}}`",
                self.malformed
            ));
        }
        parts.join(" and ")
    }
}

/// Walk every expandable string inside `config` and apply [`expand_env_vars`] with the process
/// environment.
pub(crate) fn expand_server_config(config: &mut McpServerConfig) -> Unresolved {
    let mut unresolved = Unresolved::default();
    let mut record = |expansion: Expansion, secret_bearing: bool| -> String {
        let Expansion {
            text,
            missing,
            malformed,
        } = expansion;
        if secret_bearing && (!missing.is_empty() || !malformed.is_empty()) {
            unresolved.in_secret_bearing_fields = true;
        }
        for name in missing {
            if !unresolved.names.contains(&name) {
                unresolved.names.push(name);
            }
        }
        for reference in malformed {
            if !unresolved.malformed.contains(&reference) {
                unresolved.malformed.push(reference);
            }
        }
        text
    };

    let lookup = |name: &str| std::env::var(name).ok();

    if let Some(command) = &config.command {
        config.command = Some(record(expand_env_vars(command, lookup), false));
    }
    if let Some(args) = &mut config.args {
        for arg in args {
            *arg = record(expand_env_vars(arg, lookup), true);
        }
    }
    if let Some(env) = &mut config.env {
        let mut new_env: HashMap<String, String> = HashMap::with_capacity(env.len());
        for (key, value) in env.iter() {
            new_env.insert(key.clone(), record(expand_env_vars(value, lookup), true));
        }
        *env = new_env;
    }
    if let Some(url) = &config.url {
        config.url = Some(record(expand_env_vars(url, lookup), true));
    }
    if let Some(headers) = &mut config.headers {
        let mut new_headers: HashMap<String, String> = HashMap::with_capacity(headers.len());
        for (key, value) in headers.iter() {
            new_headers.insert(key.clone(), record(expand_env_vars(value, lookup), true));
        }
        *headers = new_headers;
    }
    // The helper is a path Meka runs, like `command`: a miss names a program that will not be
    // found, and fails on its own.
    if let Some(helper) = &config.headers_helper {
        config.headers_helper = Some(record(expand_env_vars(helper, lookup), false));
    }
    unresolved
}

#[cfg(test)]
mod tests;
