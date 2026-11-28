//! The editor at the other end of the connection: what it advertised on `initialize`, which the
//! session updates and the file service read, and what it is answered.

use std::sync::Arc;

use agent_client_protocol::v1::schema::{
    AgentCapabilities, ClientCapabilities, Implementation, InitializeRequest, InitializeResponse,
    PromptCapabilities, SessionAdditionalDirectoriesCapabilities, SessionCapabilities,
    SessionCloseCapabilities, SessionDeleteCapabilities, SessionForkCapabilities,
    SessionListCapabilities, SessionResumeCapabilities,
};

/// Answer the editor's `initialize`: what it advertised is kept in `client_state`, and what Meka
/// offers is answered, an image accepted as `vision` says, the process default profile's.
pub(super) fn initialized(
    request: &InitializeRequest,
    client_state: &SharedClientState,
    vision: bool,
) -> InitializeResponse {
    // Stash the client's advertised capabilities (so the file service and the session
    // updates can gate on them) and the client's self-identifying `Implementation`
    // (logged here, available for diagnostics elsewhere). Both are small clones.
    let client = describe_client(request.client_info.as_ref());
    tracing::info!("ACP client connected: {client}");
    client_state.record_initialize(
        request.client_capabilities.clone(),
        request.client_info.clone(),
    );

    // Advertise the optional session methods. Each marker is an empty struct;
    // presence signals support.
    let session_caps = SessionCapabilities::new()
        .additional_directories(Some(SessionAdditionalDirectoriesCapabilities::new()))
        .list(Some(SessionListCapabilities::new()))
        .delete(Some(SessionDeleteCapabilities::new()))
        .resume(Some(SessionResumeCapabilities::new()))
        .fork(Some(SessionForkCapabilities::new()))
        .close(Some(SessionCloseCapabilities::new()));
    // Meka accepts `text`, `resource_link`, and embedded `resource` (@-mention)
    // blocks in `session/prompt`, so `embedded_context` is advertised true. `image`
    // follows the process default profile's `vision` flag; a session on another
    // profile answers for itself at `session/prompt`. `audio` stays false. Each
    // field is set explicitly so the contract is visible in the initialize response
    // and a future SDK default change cannot quietly flip it.
    //
    // `mcp_capabilities` is omitted: Meka sources MCP servers from its own config
    // file and ignores `session/new`'s `mcpServers`, so advertising `{ http: true,
    // sse: true }` would be false.
    let capabilities = AgentCapabilities::new()
        .load_session(true)
        .session_capabilities(session_caps)
        .prompt_capabilities(
            PromptCapabilities::new()
                .image(vision)
                .audio(false)
                .embedded_context(true),
        );
    // The SDK negotiates the version on the wire: a request for one this build
    // does not speak arrives rewritten to the one it does, and the response is
    // stamped with the same, so the handler echoes what it was handed.
    InitializeResponse::new(request.protocol_version)
        .agent_capabilities(capabilities)
        .agent_info(Implementation::new("meka", env!("CARGO_PKG_VERSION")).title("Meka"))
}

/// Late-bound view of everything the connected client told us on `initialize`: its advertised
/// capabilities and its self-identifying `Implementation` (name + version). Default is the
/// all-`false` `ClientCapabilities` and a `None` identity, so what reads it before `initialize`
/// arrives correctly sees "delegation unavailable" and "client unknown" until the handler fills it
/// in.
#[derive(Clone, Default)]
pub(crate) struct SharedClientState {
    pub(super) inner: Arc<std::sync::RwLock<ClientStateInner>>,
}
#[derive(Clone, Default)]
pub(super) struct ClientStateInner {
    pub(super) capabilities: ClientCapabilities,
    /// Logged once on `initialize`.
    #[allow(dead_code, reason = "recorded for diagnostics; read only by tests")]
    pub(super) info: Option<Implementation>,
}
impl SharedClientState {
    /// Record both halves of the client-side initialize payload in one write. Called exactly once
    /// per process today (the `initialize` handler), but tolerant of re-initialization if a future
    /// client ever resends.
    pub(super) fn record_initialize(
        &self,
        capabilities: ClientCapabilities,
        info: Option<Implementation>,
    ) {
        let mut guard = meka_base::sync::write(&self.inner);
        *guard = ClientStateInner { capabilities, info };
    }

    pub(super) fn capabilities(&self) -> ClientCapabilities {
        meka_base::sync::read(&self.inner).capabilities.clone()
    }

    /// Whether the client renders `compaction_update`, which the protocol lets an agent send only
    /// once the client advertised `session.compaction`.
    pub(super) fn renders_compactions(&self) -> bool {
        meka_base::sync::read(&self.inner)
            .capabilities
            .session
            .as_ref()
            .is_some_and(|session| session.compaction.is_some())
    }

    /// Whether the client renders `notice`, which the protocol lets an agent send only once the
    /// client advertised `session.notices`.
    pub(super) fn renders_notices(&self) -> bool {
        meka_base::sync::read(&self.inner)
            .capabilities
            .session
            .as_ref()
            .is_some_and(|session| session.notices.is_some())
    }

    /// Whether the client renders agent-owned terminals from Meka's `_meta` frames.
    ///
    /// Deliberately not the typed `terminal` capability: that one says the client implements
    /// `terminal/*` so an agent can run commands *in the client*, which Meka never does. A client
    /// can offer that and still have no idea what [`META_TERMINAL_INFO`] means.
    ///
    /// [`META_TERMINAL_INFO`]: super::cards::META_TERMINAL_INFO
    pub(super) fn renders_agent_terminals(&self) -> bool {
        self.capabilities()
            .meta
            .as_ref()
            .and_then(|meta| meta.get(CAP_TERMINAL_OUTPUT))
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false)
    }

    #[cfg(test)]
    pub(super) fn client_info(&self) -> Option<Implementation> {
        meka_base::sync::read(&self.inner).info.clone()
    }
}
/// Render an `Implementation` as a `"name version"` pair for the `initialize` log line. `None`
/// renders as `"<unknown> <unknown>"` so the log shape is stable across clients that omit
/// `client_info` entirely.
pub(super) fn describe_client(info: Option<&Implementation>) -> String {
    match info {
        Some(implementation) => format!("{} {}", implementation.name, implementation.version),
        None => "<unknown> <unknown>".to_string(),
    }
}

/// `clientCapabilities._meta` key a client sets to say it renders agent-owned terminals from the
/// `_meta` frames below. Distinct from the typed `terminal` capability, which means "I implement
/// `terminal/*` requests" -- a client can do that without understanding these frames at all. Zed
/// advertises both; gating on the wrong one would send terminal content blocks to a client that
/// resolves them to nothing and so displays no output, which is the failure this whole path exists
/// to fix.
pub(super) const CAP_TERMINAL_OUTPUT: &str = "terminal_output";

#[cfg(test)]
mod tests;
