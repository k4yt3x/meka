//! What a session asks the editor: the approvals and elicitations its prompts put to it, each
//! answered back through the session, and the files it reads and writes through the editor's
//! `fs/*` methods.

use std::{collections::HashMap, path::Path, sync::Arc};

use agent_client_protocol::v1::schema::{
    ClientCapabilities, PermissionOption, PermissionOptionKind, ReadTextFileRequest,
    RequestPermissionRequest, ToolCallStatus, ToolCallUpdate, ToolCallUpdateFields,
    WriteTextFileRequest,
};
use meka_base::ports::{ElicitationPrompt, ElicitationResponse, PermissionOutcome};
use meka_runtime::{
    event::{Answer, ApprovalAnswer, ObserverId, Prompt, PromptId, PromptKind},
    handle::SessionHandle,
    prompt::{FileService, Served},
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::{
    Sent, Wire,
    approval::{
        OPTION_ALLOW_ALWAYS, OPTION_ALLOW_ONCE, OPTION_REJECT_ALWAYS, OPTION_REJECT_ONCE,
        approval_arguments_block, sticky_option_label, translate_permission_outcome,
    },
    cards::{text_content_block, tool_kind_for},
    client::SharedClientState,
    elicitation,
    errors::classify_fs_error,
    is_connection_gone,
    messages::notice_update,
    updates::Ask,
};

/// What a request put to the editor asks the session's reader to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Relayed {
    /// The editor answered `cancelled` an approval that turn `turn` asked, which says the turn is
    /// cancelled: the reader stops it as the editor's own `session/cancel` does
    /// ([`super::host_stop`]), and the stop closes the prompt.
    Cancelled { turn: Uuid },
    /// A request found the connection gone ([`super::is_connection_gone`]): the reader asks the
    /// runtime to stop for leaving ([`meka_runtime::process::Runtime::stop_for_leaving`]).
    Tripped,
}

/// A request put to the editor for a prompt, until the prompt closes.
struct Asked {
    task: tokio::task::JoinHandle<()>,
    /// The tool an approval is asked for.
    tool: Option<String>,
}

/// The prompts of one session put to the editor: each opened is asked on a task of its own, so a
/// question nobody answers holds nothing else up, and answered back through the session as the
/// observer that attended it.
pub(crate) struct Relay {
    wire: Wire,
    client: SharedClientState,
    session: SessionHandle,
    observer: ObserverId,
    asked: HashMap<PromptId, Asked>,
    told: mpsc::UnboundedSender<Relayed>,
}

impl Relay {
    /// The relay of `session`'s prompts to the editor on `wire`, which advertised `client`,
    /// answering as `observer`; and what its requests ask of the session's reader.
    pub(crate) fn new(
        wire: Wire,
        client: SharedClientState,
        session: SessionHandle,
        observer: ObserverId,
    ) -> (Self, mpsc::UnboundedReceiver<Relayed>) {
        let (told, telling) = mpsc::unbounded_channel();
        let relay = Self {
            wire,
            client,
            session,
            observer,
            asked: HashMap::new(),
            told,
        };
        (relay, telling)
    }

    /// Put `ask` to the editor.
    pub(crate) fn ask(&mut self, ask: Ask) {
        let Ask { prompt, card } = ask;
        let id = prompt.id;
        let asking = Asking {
            wire: self.wire.clone(),
            client: self.client.clone(),
            session: self.session.clone(),
            observer: self.observer,
            told: self.told.clone(),
        };
        let tool = match &prompt.kind {
            PromptKind::Approval { tool_name, .. } => Some(tool_name.clone()),
            PromptKind::Elicitation { .. } => None,
        };
        let task = tokio::spawn(async move {
            match card {
                Some((card, title)) => asking.approval(prompt, card, title).await,
                None => asking.elicitation(prompt).await,
            }
        });
        self.asked.insert(id, Asked { task, tool });
    }

    /// `prompt` closed: the request put to the editor for it ends unanswered, since an answer the
    /// session can no longer take is one the editor need not give.
    pub(crate) fn closed(&mut self, prompt: PromptId, expired: bool) {
        let Some(asked) = self.asked.remove(&prompt) else {
            return;
        };
        asked.task.abort();
        // A client that is connected but never answers fires no stop; an unanswered prompt is not
        // consent.
        if expired && let Some(tool) = asked.tool {
            tracing::warn!(
                "the client did not answer the approval prompt for '{tool}' within {timeout:?}; \
                 denying it",
                timeout = meka_base::ports::APPROVAL_TIMEOUT,
            );
        }
    }
}

impl Drop for Relay {
    fn drop(&mut self) {
        for asked in self.asked.values() {
            asked.task.abort();
        }
    }
}

/// What one request put to the editor holds.
struct Asking {
    wire: Wire,
    client: SharedClientState,
    session: SessionHandle,
    observer: ObserverId,
    told: mpsc::UnboundedSender<Relayed>,
}

impl Asking {
    /// Ask the editor to approve `prompt`'s call on `card`, titled `title`, and answer with what
    /// it picked, "always" as the session's own.
    async fn approval(self, prompt: Prompt, card: String, title: String) {
        let PromptKind::Approval {
            tool_name, input, ..
        } = &prompt.kind
        else {
            return;
        };
        // The sticky options name the tool, which is their scope: the prompt beside them shows one
        // call, and a bare "Always allow" reads as approving that call alone.
        let options = vec![
            PermissionOption::new(OPTION_ALLOW_ONCE, "Allow", PermissionOptionKind::AllowOnce),
            PermissionOption::new(
                OPTION_ALLOW_ALWAYS,
                sticky_option_label("allow", tool_name),
                PermissionOptionKind::AllowAlways,
            ),
            PermissionOption::new(OPTION_REJECT_ONCE, "Deny", PermissionOptionKind::RejectOnce),
            PermissionOption::new(
                OPTION_REJECT_ALWAYS,
                sticky_option_label("deny", tool_name),
                PermissionOptionKind::RejectAlways,
            ),
        ];
        let fields = ToolCallUpdateFields::new()
            .kind(tool_kind_for(tool_name))
            .title(title)
            .status(ToolCallStatus::Pending)
            .content(vec![text_content_block(approval_arguments_block(input))])
            .raw_input(input.clone());
        let request = RequestPermissionRequest::new(
            self.wire.session_id.clone(),
            ToolCallUpdate::new(card, fields),
            options,
        );
        let answer = match self
            .wire
            .connection
            .send_request(request)
            .block_task()
            .await
        {
            Ok(response) => {
                let mut for_the_session = false;
                match translate_permission_outcome(response.outcome, tool_name, |_| {
                    for_the_session = true;
                }) {
                    PermissionOutcome::Allow if for_the_session => {
                        ApprovalAnswer::AllowForTheSession
                    }
                    PermissionOutcome::Allow => ApprovalAnswer::Allow,
                    PermissionOutcome::Deny if for_the_session => ApprovalAnswer::DenyForTheSession,
                    PermissionOutcome::Deny => ApprovalAnswer::Deny,
                    // The protocol's word for a prompt turn cancelled before the user answered:
                    // the editor says the turn is cancelled, and its stop closes the prompt. A
                    // background run's question names no turn, and is denied.
                    PermissionOutcome::Canceled => match prompt.turn_id {
                        Some(turn) => {
                            self.tell(Relayed::Cancelled { turn });
                            return;
                        }
                        None => ApprovalAnswer::Deny,
                    },
                }
            }
            // The connection gone: the stop the latch asks for closes a turn's prompt, and an
            // answer here would reach the session ahead of it.
            Err(error) if is_connection_gone(&error) => {
                tracing::debug!("failed to send session/request_permission: {error}");
                if self.wire.lost() == Sent::Tripped {
                    self.tell(Relayed::Tripped);
                }
                if prompt.turn_id.is_some() {
                    return;
                }
                ApprovalAnswer::Deny
            }
            // The editor answered this one request with a failure, which is no consent, and it is
            // still there to be asked the next.
            Err(error) => {
                tracing::warn!(
                    "the client answered the approval prompt for '{tool_name}' with a failure; \
                     denying it: {error}"
                );
                ApprovalAnswer::Deny
            }
        };
        self.answer(&prompt, Answer::Approval(answer)).await;
    }

    /// Show the editor `prompt`'s elicitation, and answer with what it said; declined, with a
    /// notice of why, when it cannot be asked or the editor's answer is a failure.
    async fn elicitation(self, prompt: Prompt) {
        let PromptKind::Elicitation {
            server,
            message,
            kind,
        } = &prompt.kind
        else {
            return;
        };
        let wait = prompt
            .expires_at
            .and_then(|at| (at - prompt.opened_at).to_std().ok())
            .unwrap_or(meka_base::ports::ELICITATION_TIMEOUT);
        let shown = ElicitationPrompt {
            server_name: server.clone(),
            kind: kind.clone(),
            message: message.clone(),
            deadline: tokio::time::Instant::now() + wait,
            subagent_id: (self.session.id() != Some(prompt.asked_by)).then_some(prompt.asked_by),
        };
        let response = match elicitation::to_acp_request(&shown, &self.wire.session_id) {
            None => {
                self.declined(server, "its schema uses a field type ACP cannot express");
                ElicitationResponse::Decline
            }
            Some(request) => match self
                .wire
                .connection
                .send_request(request)
                .block_task()
                .await
            {
                Ok(response) => elicitation::from_acp_action(response.action),
                Err(error) => {
                    self.declined(server, &format!("elicitation/create failed: {error}"));
                    ElicitationResponse::Decline
                }
            },
        };
        self.answer(&prompt, Answer::Elicitation(response)).await;
    }

    /// Say in the transcript why an elicitation from `server` was declined for the person, since
    /// the call waiting on it fails next and nothing else names the cause.
    fn declined(&self, server: &str, reason: &str) {
        let notice = meka_base::ports::Notice::elicitation_declined(server, reason);
        let update = notice_update(&notice, self.client.renders_notices());
        if self.wire.send(update) == Sent::Tripped {
            self.tell(Relayed::Tripped);
        }
    }

    async fn answer(&self, prompt: &Prompt, answer: Answer) {
        // Refused when the prompt closed meanwhile, which then says how.
        if let Err(error) = self.session.answer(self.observer, prompt.id, answer).await {
            tracing::debug!("the editor's answer to a prompt was not taken: {error}");
        }
    }

    fn tell(&self, relayed: Relayed) {
        if self.told.send(relayed).is_err() {
            tracing::debug!("the session's reader is gone; nothing to tell it");
        }
    }
}

/// An editor's buffers as the session's files: what `fs/read_text_file` and
/// `fs/write_text_file` serve, each raced against the stop of the work that asked.
pub(crate) struct EditorFiles {
    wire: Wire,
    writes: bool,
}

impl EditorFiles {
    /// The file service of an editor that advertised `capabilities`, when
    /// `[acp].client_filesystem` (`client_filesystem`) lets the file tools use it; none for an
    /// editor that serves no reads, whose files are the disk's: a write follows the read ahead of
    /// it, and a write such an editor would serve has no read of its to follow.
    pub(crate) fn attached(
        wire: Wire,
        capabilities: &ClientCapabilities,
        client_filesystem: bool,
    ) -> Option<Arc<dyn FileService>> {
        let writes = capabilities.fs.write_text_file;
        (client_filesystem && capabilities.fs.read_text_file)
            .then(|| Arc::new(Self { wire, writes }) as Arc<dyn FileService>)
    }
}

/// What the editor's refusal of an `fs/*` call is to a file tool: one that will not serve the path
/// is not the editor's, so the disk is; any other may be an editor holding unsaved text, and
/// fails the call in the words `classify_fs_error` gives the failure.
fn refused<T>(method: &str, error: &agent_client_protocol::Error) -> Served<T> {
    let error = classify_fs_error(method, error);
    if error.is_unservable_path() {
        Served::NotMine
    } else {
        Served::Failed {
            message: error.to_string(),
            transient: true,
        }
    }
}

#[async_trait::async_trait]
impl FileService for EditorFiles {
    async fn read(
        &self,
        path: &Path,
        line: Option<u32>,
        limit: Option<u32>,
        stop: &CancellationToken,
    ) -> Served<String> {
        let mut request =
            ReadTextFileRequest::new(self.wire.session_id.clone(), path.to_path_buf());
        if let Some(line) = line {
            request = request.line(line);
        }
        if let Some(limit) = limit {
            request = request.limit(limit);
        }
        // A client is entitled to drop a request once the person has pressed stop, and the
        // future would then never resolve.
        tokio::select! {
            biased;
            () = stop.cancelled() => Served::Stopped,
            result = self.wire.connection.send_request(request).block_task() => match result {
                Ok(response) => Served::Done(response.content),
                Err(error) => refused("fs/read_text_file", &error),
            },
        }
    }

    async fn write(&self, path: &Path, content: &str, stop: &CancellationToken) -> Served<()> {
        if !self.writes {
            return Served::NotMine;
        }
        let request = WriteTextFileRequest::new(
            self.wire.session_id.clone(),
            path.to_path_buf(),
            content.to_string(),
        );
        tokio::select! {
            biased;
            () = stop.cancelled() => Served::Stopped,
            result = self.wire.connection.send_request(request).block_task() => match result {
                Ok(_) => Served::Done(()),
                Err(error) => refused("fs/write_text_file", &error),
            },
        }
    }

    fn writes(&self) -> bool {
        self.writes
    }
}

#[cfg(test)]
mod tests;
