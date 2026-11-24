//! Transport construction helpers for MCP: building stdio child commands and the streamable-HTTP
//! transport config (headers, auth tokens, dynamic header helpers).

use meka_base::{
    config::McpServerConfig,
    error::{MekaError, Result},
};
use tokio::process::Command;

/// Build a [`Command`] for a stdio MCP server, wrapping shell shims in `cmd /c` on Windows so
/// `npx`, `*.cmd`, and `*.bat` executables can be launched directly as a command string. Unix paths
/// pass through unchanged.
pub(crate) fn build_stdio_command(command_str: &str, args: &[String]) -> Command {
    #[cfg(windows)]
    {
        let lower = command_str.to_ascii_lowercase();
        let is_shim = lower == "npx"
            || lower == "yarn"
            || lower == "pnpm"
            || lower.ends_with(".cmd")
            || lower.ends_with(".bat")
            || lower.ends_with(".ps1");
        if is_shim {
            // The args are not shell-quoted here: `Command` escapes them for CreateProcess's
            // lpCommandLine itself.
            let mut cmd = Command::new("cmd");
            cmd.arg("/c").arg(command_str).args(args);
            return cmd;
        }
    }
    let _ = (command_str, args);
    let mut cmd = Command::new(command_str);
    cmd.args(args);
    cmd
}

/// Build the shared HTTP transport config (URL, bearer token, custom headers) used by both the auth
/// and no-auth paths.
pub(super) async fn build_http_transport_config(
    server_name: &str,
    config: &McpServerConfig,
    // The server's stored bearer, already read from `mcp_credentials`. Passed in rather than
    // looked up here because a transport has no business knowing where a secret lives.
    bearer: Option<&str>,
    // The installation's config directory, which a relative `headers_helper` is beside.
    config_dir: Option<&std::path::Path>,
) -> Result<rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig> {
    let url = config
        .url
        .as_deref()
        .ok_or_else(|| MekaError::McpConnection {
            server_name: server_name.to_string(),
            message: "http transport requires `url`".to_string(),
        })?;

    let mut transport_config =
        rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig::with_uri(url);

    if let Some(token) = bearer {
        transport_config = transport_config.auth_header(token.to_string());
    }

    // Merge dynamic headers from the optional `headers_helper` script on top of the static
    // `headers` map (dynamic values override static ones).
    let mut merged_headers: std::collections::HashMap<String, String> =
        config.headers.clone().unwrap_or_default();
    if let Some(script) = &config.headers_helper {
        let dynamic = run_headers_helper(server_name, url, script, config_dir).await?;
        merged_headers.extend(dynamic);
    }

    if !merged_headers.is_empty() {
        let mut header_map = std::collections::HashMap::new();
        for (key, value) in &merged_headers {
            let header_name =
                reqwest::header::HeaderName::from_bytes(key.as_bytes()).map_err(|error| {
                    MekaError::McpConnection {
                        server_name: server_name.to_string(),
                        message: format!("invalid header name '{key}': {error}"),
                    }
                })?;
            let header_value = reqwest::header::HeaderValue::from_str(value).map_err(|error| {
                MekaError::McpConnection {
                    server_name: server_name.to_string(),
                    message: format!("invalid header value for '{key}': {error}"),
                }
            })?;
            header_map.insert(header_name, header_value);
        }
        transport_config = transport_config.custom_headers(header_map);
    }

    Ok(transport_config)
}

/// Execute `headers_helper` and parse its stdout as an `Name: Value\n` stream, returning a map
/// merged into the HTTP transport's custom headers.
///
/// The script runs on every connect (not per request) with a 15-second wall-clock timeout, as the
/// root of a tree of its own, so a timeout or a connect that is dropped ends whatever it started.
/// `MEKA_MCP_SERVER_NAME` and `MEKA_MCP_SERVER_URL` are injected so one helper can serve multiple
/// servers.
async fn run_headers_helper(
    server_name: &str,
    url: &str,
    script: &str,
    config_dir: Option<&std::path::Path>,
) -> Result<std::collections::HashMap<String, String>> {
    use std::process::Stdio;

    use meka_base::process::{Capture, Ended, Keep};

    let connection_error = |message: String| MekaError::McpConnection {
        server_name: server_name.to_string(),
        message,
    };

    // Absolute, or relative to the directory `config.toml` is in: never to the process's working
    // directory, which would run a different helper per launch directory for one config, and
    // never a bare name searched on `PATH`, which would run whatever the path holds under that
    // name.
    let script_path = std::path::Path::new(script);
    let resolved: std::path::PathBuf = if script_path.is_absolute() {
        script_path.to_path_buf()
    } else {
        let Some(config_dir) = config_dir else {
            return Err(connection_error(format!(
                "`headers_helper` '{script}' is relative and no config directory resolves to \
                 place it beside"
            )));
        };
        config_dir.join(script)
    };
    if !resolved.is_file() {
        return Err(connection_error(format!(
            "`headers_helper` '{script}' is not a file at {}",
            resolved.display()
        )));
    }

    let mut command = Command::new(&resolved);
    command
        .env("MEKA_MCP_SERVER_NAME", server_name)
        .env("MEKA_MCP_SERVER_URL", url)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let child = meka_base::process::spawn_tree(&mut command).map_err(|error| {
        connection_error(format!(
            "failed to spawn `headers_helper` '{script}': {error}"
        ))
    })?;

    // stdout is the header list, rarely more than a few KiB; stderr is repeated verbatim in the
    // error message, so it is kept tight.
    const MAX_HELPER_STDOUT_BYTES: usize = 64 * meka_base::text::KIB;
    const MAX_HELPER_STDERR_BYTES: usize = 4 * meka_base::text::KIB;
    // How long the helper's output is waited for once it has exited: a process it started and
    // left behind can hold the pipe open, and the connect is not held for it.
    const HELPER_DRAIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

    // Read while the helper runs, not after it exits: one that writes more than a pipe holds
    // blocks until it is read, and would otherwise sit out the timeout. What is past the cap is
    // read and dropped, for the same reason.
    let capture = Capture {
        stdout: Keep::Head(MAX_HELPER_STDOUT_BYTES),
        stderr: Keep::Head(MAX_HELPER_STDERR_BYTES),
        sink: None,
    };
    let finished = meka_base::process::run(
        child,
        capture,
        Some(std::time::Duration::from_secs(15)),
        None,
        HELPER_DRAIN_TIMEOUT,
    )
    .await
    .map_err(|error| {
        connection_error(format!(
            "failed to wait for `headers_helper` '{script}': {error}"
        ))
    })?;
    let status = match finished.ended {
        Ended::Exited(status) => status,
        // Nothing stops the helper and nothing spends a budget, so its timeout is the one way it
        // is ended.
        Ended::TimedOut | Ended::Stopped | Ended::OutputBound => {
            return Err(connection_error(format!(
                "`headers_helper` '{script}' timed out after 15s"
            )));
        }
    };
    if finished.drained.stopped_early {
        tracing::debug!(
            "`headers_helper` '{script}' left its output open past its exit; its headers are what \
             it printed until then"
        );
    }

    if !status.success() {
        let stderr_text = String::from_utf8_lossy(&finished.drained.stderr.bytes);
        return Err(connection_error(format!(
            "`headers_helper` '{}' exited with status {}: {}",
            script,
            status.code().unwrap_or(-1),
            stderr_text.trim()
        )));
    }

    let stdout = String::from_utf8_lossy(&finished.drained.stdout.bytes);
    parse_header_lines(&stdout).map_err(|message| {
        connection_error(format!("`headers_helper` '{script}' output: {message}"))
    })
}

fn parse_header_lines(
    text: &str,
) -> std::result::Result<std::collections::HashMap<String, String>, String> {
    let mut out = std::collections::HashMap::new();
    for (line_no, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (name, value) = line
            .split_once(':')
            .ok_or_else(|| format!("line {} missing ':' separator", line_no + 1))?;
        out.insert(name.trim().to_string(), value.trim().to_string());
    }
    Ok(out)
}

#[cfg(test)]
mod tests;
