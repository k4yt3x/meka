//! The errors between Meka and the editor, each way: what a `MekaError` answers a request with
//! on this wire, and what an editor's refusal of an `fs/*` request means to the file tools.

use meka_base::{error::MekaError, frontend::FrontendError};

/// An internal error (`-32603`) whose data is `message`.
pub(super) fn internal_error(message: impl ToString) -> agent_client_protocol::Error {
    agent_client_protocol::Error::internal_error().data(message.to_string())
}

/// Build a JSON-RPC `InvalidParams` error (`-32602`) with a free-form human-readable message in the
/// `data` field. Mirrors [`internal_error`] but for the input-validation cases (unknown sessionId,
/// malformed UUID, unsupported level, non-text content). Clients can rely on the JSON-RPC code to
/// distinguish "bad input" from "server failure".
pub(super) fn invalid_params_error(message: impl ToString) -> agent_client_protocol::Error {
    agent_client_protocol::Error::invalid_params().data(message.to_string())
}

/// The JSON-RPC error a [`MekaError`] becomes on this host, decided once for every handler.
///
/// A refusal the caller can act on is `InvalidParams`: a session that is not there, a turn already
/// holding it, anything else the caller named that is not there (a task, a schedule), a level or
/// profile this configuration does not have, an empty prompt, a sub-agent's id, a session another
/// process holds, a request over the profile's own size ceiling, and the configuration and usage
/// refusals that name their remedy. Their `Display` is the `data`, so no handler rewrites the
/// sentence, except a login that must be redone, whose `Display` quotes the upstream: its `data` is
/// its sentence, and the quote travels as an upstream's text does.
///
/// **Everything else is withheld on the same terms `ProblemDetail::for_error` withholds it**, which
/// is why this takes `relay_provider_errors` rather than reading it: a `.into()` that silently
/// picked a policy is how one surface of a deployment configured to withhold goes on publishing.
/// The three classes and why each is what it is:
///
/// - An upstream's own response body, and the `format_reqwest_error` chain that stands in for one
///   when nothing answered, travel only when the operator said so. That text can name the
///   *operator's* account with the provider and its rate-limit posture, and an editor is a client
///   like any other. Bounded by [`meka_base::error::bounded_upstream_body`], the same bound the
///   HTTP host applies, since a misconfigured `base_url` can answer with megabytes.
/// - An MCP connector's reason never travels. It is Meka's own subprocess text and has carried a
///   spawn failure complete with its command line and path; the server *names* do travel, which is
///   the part an operator acts on.
/// - `Database` and `Io` never travel: they name Meka's own store path or the operator's
///   filesystem. Logged, and answered with the sentence that says where the detail went.
///
/// Every arm logs what it withholds, so nothing is lost, only moved.
pub(super) fn acp_error_for(
    error: &MekaError,
    relay_provider_errors: bool,
) -> agent_client_protocol::Error {
    // Closured rather than repeated per arm, for the reason `for_error`'s `attach` is: the arms
    // must not drift into disagreeing about what relaying means. `sentence` is Meka's own and is
    // identical either way, so a client reading only the message is unaffected by the switch.
    let withhold_or_relay = |sentence: &str, upstream: &str| {
        tracing::warn!("{sentence}: {upstream}");
        if relay_provider_errors {
            format!(
                "{sentence}: {}",
                meka_base::error::bounded_upstream_body(upstream)
            )
        } else {
            sentence.to_string()
        }
    };
    // Ahead of the kind match, whose refusal arm sends the `Display`, upstream quote and all.
    if let MekaError::AccountLoginSpent { message, .. } = error {
        return invalid_params_error(withhold_or_relay(&error.sentence(), message));
    }
    // Classified by the kind every surface reads, so a refusal added to `MekaError` lands where
    // its kind says rather than in a catch-all here.
    match error.kind() {
        meka_base::error::ErrorKind::InvalidBody
        | meka_base::error::ErrorKind::RequestTooLarge
        | meka_base::error::ErrorKind::SessionNotDrivable
        | meka_base::error::ErrorKind::SessionLocked
        | meka_base::error::ErrorKind::SessionNotFound
        | meka_base::error::ErrorKind::NotFound
        | meka_base::error::ErrorKind::TurnInFlight
        | meka_base::error::ErrorKind::AccountInUse => invalid_params_error(error),
        meka_base::error::ErrorKind::Provider
        | meka_base::error::ErrorKind::ProviderUnavailable
        | meka_base::error::ErrorKind::ProviderExhausted
        | meka_base::error::ErrorKind::ContextOverflow
        | meka_base::error::ErrorKind::OutputCapTooLarge => internal_error(withhold_or_relay(
            &error.sentence(),
            error.upstream_body().unwrap_or_default(),
        )),
        // The names travel and the reasons do not: a connector's reason has carried a spawn
        // failure complete with the command line and its path.
        meka_base::error::ErrorKind::McpUnavailable => {
            tracing::warn!("an MCP server kept the request from running: {error}");
            internal_error(error.sentence())
        }
        // The operator's `ca_cert_file`, proxy or `base_url`. Its own words are for the terminal
        // `meka acp` was started from, not for the editor on the other end of the pipe, which can
        // do nothing with a path in someone else's configuration file.
        _ if matches!(error, MekaError::Installation(_)) => {
            tracing::error!("installation error: {error}");
            internal_error("Meka is misconfigured; the detail is in the Meka log")
        }
        // A store path, a filesystem path, or a fault nobody classified. The `Display` names
        // Meka's own directories either way.
        _ => {
            tracing::error!("agent error reported to the client: {error}");
            internal_error("Meka could not complete this request; the detail is in the Meka log")
        }
    }
}

/// The words of a [`MekaError`] a notice may carry: what [`acp_error_for`] would have given a
/// request, read back out of the error it builds, since the ACP helpers keep the sentence in
/// `data` and leave `message` to JSON-RPC's own "Internal error". One accessor, so a notice and a
/// response never say different things about one failure.
pub(super) fn acp_error_text(error: &MekaError, relay_provider_errors: bool) -> String {
    let error = acp_error_for(error, relay_provider_errors);
    error
        .data
        .as_ref()
        .and_then(|data| data.as_str())
        .map(str::to_string)
        .unwrap_or(error.message)
}

/// [`acp_error_for`] for a builder or a door that answers in `anyhow`: a [`MekaError`] inside is
/// mapped as itself, and anything else is an `InternalError` naming neither, since an `anyhow`
/// chain from a builder ends in whatever the provider registry or the store said. `context` goes to
/// the log with it. The twin of the HTTP host's `agent_build_problem`.
pub(super) fn build_failure_error(
    context: &str,
    error: &anyhow::Error,
    relay_provider_errors: bool,
) -> agent_client_protocol::Error {
    match error.downcast_ref::<MekaError>() {
        Some(error) => acp_error_for(error, relay_provider_errors),
        None => {
            tracing::error!("{context}: {error:#}");
            internal_error(format!("{context}; the detail is in the Meka log"))
        }
    }
}

/// Classify an `fs/*` failure into the one distinction the file tools route on.
///
/// `ResourceNotFound` (`-32002`) is the protocol's way for a client to say it will not serve a
/// path. Which paths those are is the client's business and differs between editors -- Zed answers
/// it for anything outside the project it has open, another client may serve any absolute path --
/// which is exactly why Meka asks per path instead of modeling any editor's rule. Every other
/// code (transport, timeout, an internal error inside the client) leaves open the possibility that
/// the client owns the file and holds unsaved changes for it, so it must not route around it.
pub(super) fn classify_fs_error(
    method: &str,
    error: &agent_client_protocol::Error,
) -> FrontendError {
    let message = format!("{method} failed: {error}");
    if error.code == agent_client_protocol::ErrorCode::RESOURCE_NOT_FOUND {
        FrontendError::unservable_path(message)
    } else {
        FrontendError::new(message)
    }
}

#[cfg(test)]
mod tests;
