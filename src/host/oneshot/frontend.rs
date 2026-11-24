//! The frontend of a one-shot run: it keeps the agent's last text block for the host to print when
//! the turn ends, and says nothing while the turn runs.
//!
//! The answer a one-shot prints is the last text block the model wrote, the one after its last tool
//! call, which is what `claude -p` and `codex exec` print of theirs. The thinking, the tool calls,
//! the checklist and the progress are the process, and the process is a log: `-v` shows its
//! signposts. Nothing else reaches either stream, so a pipe gets the answer alone and a log gets
//! the lines it asked for.

use std::sync::Mutex;

use async_trait::async_trait;
use meka_base::frontend::{
    ElicitationPrompt, ElicitationResponse, Frontend, FrontendEvent, Notice, NoticeLevel,
    PermissionOutcome, PermissionRequest,
};

pub(crate) struct PlainFrontend {
    answer: Mutex<Answer>,
}

/// The turn's text blocks as they arrive, kept to the last one with words in it.
#[derive(Default)]
struct Answer {
    /// The block being written: every delta since the last tool call or nudge.
    current: String,
    /// The last block that ended with words in it, for a turn whose final block has none.
    settled: String,
    /// Whether the latest reply answered nothing: no words and no call.
    answered_nothing: bool,
}

impl Answer {
    /// A tool call or a nudge ends the block being written; what comes after is a new one.
    fn boundary(&mut self) {
        if self.current.trim().is_empty() {
            self.current.clear();
        } else {
            self.settled = std::mem::take(&mut self.current);
        }
    }

    fn last_block(&self) -> &str {
        if self.current.trim().is_empty() {
            &self.settled
        } else {
            &self.current
        }
    }
}

impl PlainFrontend {
    pub(crate) fn new() -> Self {
        Self {
            answer: Mutex::new(Answer::default()),
        }
    }

    /// The last text block the model wrote, empty for a turn that wrote none.
    pub(crate) fn answer(&self) -> String {
        meka_base::sync::lock(&self.answer).last_block().to_string()
    }

    /// Whether the turn's last reply answered nothing: no words and no call.
    pub(crate) fn answered_nothing(&self) -> bool {
        meka_base::sync::lock(&self.answer).answered_nothing
    }
}

#[async_trait]
impl Frontend for PlainFrontend {
    async fn emit(&self, event: FrontendEvent) {
        match event {
            FrontendEvent::AssistantTextDelta(text) => {
                let mut answer = meka_base::sync::lock(&self.answer);
                answer.current.push_str(&text);
                answer.answered_nothing = false;
            }
            FrontendEvent::NoAnswer => meka_base::sync::lock(&self.answer).answered_nothing = true,
            FrontendEvent::ToolCallStarted { name, .. } => {
                tracing::info!("calling tool '{name}'");
                let mut answer = meka_base::sync::lock(&self.answer);
                answer.boundary();
                answer.answered_nothing = false;
            }
            FrontendEvent::Nudged { .. }
            | FrontendEvent::BackgroundReported { .. }
            | FrontendEvent::MessageAppended { .. } => {
                meka_base::sync::lock(&self.answer).boundary();
            }
            FrontendEvent::SessionStarted { id } => tracing::info!("created session {id}"),
            FrontendEvent::Notice(notice) => log_notice(&notice),
            // Said the way a notice is: a one-shot's stdout is the answer alone, and the row the
            // screen would draw is a lifecycle signpost here.
            FrontendEvent::Compacted { record, .. } => {
                tracing::info!("{note}", note = record.note());
                meka_base::sync::lock(&self.answer).boundary();
            }
            _ => {}
        }
    }

    /// There is no human to ask. Denied rather than canceled, because nothing stopped the turn: the
    /// call was refused, and the tool result should say so.
    async fn request_permission(&self, request: PermissionRequest) -> PermissionOutcome {
        self.emit(FrontendEvent::Notice(
            Notice::approval_refused_without_asking(&request.tool_name),
        ))
        .await;
        PermissionOutcome::Deny
    }

    /// No human to ask, as for an approval: declined, and said, because the tool call that needed
    /// the answer then fails with nothing else naming the cause.
    async fn handle_elicitation(&self, prompt: ElicitationPrompt) -> ElicitationResponse {
        self.emit(FrontendEvent::Notice(Notice::elicitation_declined(
            &prompt.server_name,
            "no interactive prompt is available here",
        )))
        .await;
        ElicitationResponse::Decline
    }
}

/// A notice as a log line at its own level: what Meka has to say about the turn is not the answer,
/// and the default level shows a warning.
fn log_notice(notice: &Notice) {
    let text = &notice.text;
    match notice.level {
        NoticeLevel::Warn => tracing::warn!("{text}"),
        NoticeLevel::Info => tracing::info!("{text}"),
    }
}

#[cfg(test)]
mod tests;
