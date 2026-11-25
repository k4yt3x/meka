//! The `--oneshot` host: one turn, printed, and out.

pub(crate) mod frontend;

use meka_base::conversation::StopReason;

use super::{terminal::*, *};

/// The frontend a `--format json` run drives: nothing reaches stdout during the turn, and what the
/// turn produced is read back afterwards to assemble the one object the run prints.
///
/// Permission requests are denied, as they are on the plain one-shot path, where the approval
/// channel has no receiver: there is nobody to ask. The refusal is recorded as the same notice that
/// path prints, so the report's `notices` says why a call the model made did not run.
struct JsonFrontend {
    events: std::sync::Mutex<Vec<meka_base::frontend::FrontendEvent>>,
}

#[async_trait::async_trait]
impl meka_base::frontend::Frontend for JsonFrontend {
    async fn emit(&self, event: meka_base::frontend::FrontendEvent) {
        meka_base::sync::lock(&self.events).push(event);
    }

    async fn request_permission(
        &self,
        request: meka_base::frontend::PermissionRequest,
    ) -> meka_base::frontend::PermissionOutcome {
        self.emit(meka_base::frontend::FrontendEvent::Notice(
            meka_base::frontend::Notice::approval_refused_without_asking(&request.tool_name),
        ))
        .await;
        meka_base::frontend::PermissionOutcome::Deny
    }
}

/// One tool call as the JSON report lists it.
#[derive(serde::Serialize)]
struct ToolCallReport {
    name: String,
    input: serde_json::Value,
    /// What the model sent as the arguments when it was not a JSON object; `input` is `{}` then.
    #[serde(skip_serializing_if = "Option::is_none")]
    unparsed: Option<meka_base::conversation::UnparsedArguments>,
    is_error: bool,
}

/// The object a `--oneshot --format json` run prints: the whole turn, once, on stdout.
#[derive(serde::Serialize)]
struct TurnReport {
    /// Omitted for a turn interrupted before the session existed, which is the one way a run ends
    /// with a report and no session.
    #[serde(skip_serializing_if = "Option::is_none")]
    session_id: Option<uuid::Uuid>,
    profile: String,
    /// The class the turn's last reply stopped on (`end_turn`, `tool_use`, `max_tokens`,
    /// `context_window`, `refusal`, `content_filter`, `unknown`), or `interrupted`.
    stop_reason: &'static str,
    /// The assistant's text, the rounds joined by a blank line.
    text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    refusal_text: Option<String>,
    tool_calls: Vec<ToolCallReport>,
    usage: meka_base::stats::TokenUsage,
    /// Provider advisories raised during the turn, in order; the same shape the HTTP API's turn
    /// response carries them in.
    notices: Vec<meka_base::frontend::NoticeView>,
    /// The compactions the turn ran, in order, in the shape the `context.compacted` event has:
    /// what set each going, which strategy wrote its summary and what it replaced.
    compactions: Vec<crate::view::CompactionView>,
}

/// Fold the recorded events into the report. Usage is summed over the `TokenUsage` events the turn
/// emitted, one per turn today; the sum keeps the report right should that become one per round.
fn assemble_report(
    events: Vec<meka_base::frontend::FrontendEvent>,
    outcome: Option<meka_agent::TurnOutcome>,
    session_id: Option<uuid::Uuid>,
    profile: String,
) -> TurnReport {
    use meka_base::frontend::FrontendEvent;
    let mut text = String::new();
    // Set by a tool call or a nudge, so the next round's text starts a paragraph rather than
    // running on from the sentence the model wrote before the tool call or the reply the nudge
    // answered.
    let mut round_boundary = false;
    let mut tool_calls: Vec<ToolCallReport> = Vec::new();
    let mut started: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    let mut usage = meka_base::stats::TokenUsage::default();
    let mut notices: Vec<meka_base::frontend::NoticeView> = Vec::new();
    let mut compactions: Vec<crate::view::CompactionView> = Vec::new();
    for event in events {
        match event {
            FrontendEvent::AssistantTextDelta(delta) => {
                if round_boundary && !text.is_empty() {
                    text.push_str("\n\n");
                }
                round_boundary = false;
                text.push_str(&delta);
            }
            FrontendEvent::Nudged { .. }
            | FrontendEvent::BackgroundReported { .. }
            | FrontendEvent::MessageAppended { .. } => {
                round_boundary = true;
            }
            FrontendEvent::ToolCallStarted {
                id,
                name,
                input,
                unparsed,
                ..
            } => {
                round_boundary = true;
                started.insert(id, tool_calls.len());
                tool_calls.push(ToolCallReport {
                    name,
                    input,
                    unparsed,
                    is_error: false,
                });
            }
            FrontendEvent::ToolCallCompleted { id, is_error, .. } => {
                if let Some(index) = started.get(&id)
                    && let Some(call) = tool_calls.get_mut(*index)
                {
                    call.is_error = is_error;
                }
            }
            FrontendEvent::TokenUsage(round) => {
                usage.input_tokens += round.input_tokens;
                usage.output_tokens += round.output_tokens;
                usage.cache_creation_input_tokens += round.cache_creation_input_tokens;
                usage.cache_read_input_tokens += round.cache_read_input_tokens;
            }
            FrontendEvent::Notice(notice) => notices.push(notice.into()),
            FrontendEvent::Compacted {
                record, generation, ..
            } => {
                round_boundary = true;
                compactions.push(crate::view::CompactionView::new(&record, generation));
            }
            _ => {}
        }
    }
    let (stop_reason, refusal_text) = match outcome {
        Some(outcome) => (outcome.stop_reason.name(), outcome.refusal_text),
        None => ("interrupted", None),
    };
    TurnReport {
        session_id,
        profile,
        stop_reason,
        text,
        refusal_text,
        tool_calls,
        usage,
        notices,
        compactions,
    }
}

/// The answer on stdout, as the model wrote it: markdown source with one newline at the end,
/// terminal or pipe alike, because a one-shot is what gets piped into the next tool and a rendering
/// would hand that tool escapes. Nothing for a turn that wrote none.
///
/// A stdout that would not take the answer reaches the exit code, or `meka -p … > out.txt` against
/// a full disk reports success over an empty file. A reader that hung up is excluded: it stopped
/// reading on purpose, and every tool in a pipeline is entitled to do that.
fn print_answer(answer: &str) -> anyhow::Result<()> {
    use std::io::IsTerminal;
    let answer = answer.trim_end_matches('\n');
    if answer.trim().is_empty() {
        return Ok(());
    }
    let answer = answer_for_stdout(answer, std::io::stdout().is_terminal());
    match crate::render::write_stdout_line(&answer) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
        Err(error) => Err(anyhow::Error::new(error).context("the answer did not reach stdout")),
    }
}

/// The answer as it goes to stdout. A terminal executes what a model may have copied from what it
/// read, an escape that clears the screen or sets the clipboard, so it gets the text with every
/// control but a newline and a tab taken out, as the screen draws it; a pipe gets the bytes.
fn answer_for_stdout(answer: &str, terminal: bool) -> std::borrow::Cow<'_, str> {
    if terminal {
        std::borrow::Cow::Owned(meka_base::text::sanitize_stream_text(answer))
    } else {
        std::borrow::Cow::Borrowed(answer)
    }
}

pub(crate) async fn run_oneshot(
    config: ResolvedConfig,
    store: Store,
    opening: meka_base::conversation::ContentBlock,
    mcp_manager: Option<Arc<meka_mcp::McpClientManager>>,
) -> anyhow::Result<()> {
    let config = Arc::new(config);
    // Ahead of everything with a side effect: a run refused for an empty prompt must not have
    // created a session row, taken a lock or swept anything on the way to saying so. The outcomes
    // it carries ride on it once the session is known.
    let input = meka_agent::TurnInput::sent(vec![opening], Vec::new())?;
    // `--format json` records the turn instead of rendering it: stdout carries one object at the
    // end and nothing before it, so `meka -p … --format json | jq` sees only the object.
    let json_frontend = matches!(
        config.request.output_format,
        meka_base::config::OutputFormat::Json
    )
    .then(|| {
        Arc::new(JsonFrontend {
            events: std::sync::Mutex::new(Vec::new()),
        })
    });
    let plain_frontend = Arc::new(frontend::PlainFrontend::new());
    let oneshot_frontend: Arc<dyn meka_base::frontend::Frontend> = match &json_frontend {
        Some(frontend) => Arc::clone(frontend) as Arc<dyn meka_base::frontend::Frontend>,
        None => Arc::clone(&plain_frontend) as Arc<dyn meka_base::frontend::Frontend>,
    };
    let launch_cwd = meka_base::workspace::launch_directory()?;
    // Resolved before the agent is built, not after: which session this is decides which provider
    // profile the agent runs on, which level it runs at and which directory it opens in, and the
    // agent carries all three.
    // A pick needs the screen; a scripted run has to say which session it means.
    if config.request.session_resume == Some(meka_base::config::SessionResume::Pick) {
        anyhow::bail!("`--oneshot` cannot pick a session; name one with `-r <SESSION>`");
    }
    let ResumedSession {
        mut session_id,
        mut messages,
        lock: _session_lock,
        permission: start_permission,
        approvals: start_approvals,
        repin,
        permission_to_record,
        project,
        project_repin,
        cwd: recorded_cwd,
        announce,
    } = resolve_session_resume(&store, &config).await?;
    // The run's output starts after the resume, so the banner is its first block and what follows
    // is set off from it like every block from the one above.
    if let Some(id) = announce {
        tracing::info!("resuming session {id}");
    }
    // After the resume, whose lock is what spares the session this run was asked for.
    sweep_expired(RetentionWindows::from_config(&config), &store).await?;

    // The same deps the long-lived hosts build, so all four hosts assemble a session identically.
    let mut shared =
        build_shared_deps(Arc::clone(&config), store.clone(), mcp_manager.clone()).await?;
    shared.agent_options.one_shot = true;
    let shared = Arc::new(shared);
    let providers = Arc::clone(&shared.providers);
    // A resumed session reopens where it was, not where this shell is. See
    // `resume_working_directory`.
    let cwd = meka_base::workspace::SharedCwd::new(resume_working_directory(
        recorded_cwd,
        &launch_cwd,
        session_id,
    ));

    let shared_permission = SharedPermission::new(start_permission, config.enabled_permissions)
        .with_approvals(start_approvals);
    if start_permission == meka_base::permission::Permission::Read {
        meka_base::sandbox::warn_if_sandbox_issues(
            &meka_base::sandbox::SandboxState::new(
                config.sandbox,
                config.confine_reads,
                config.network,
                &shared.sandbox,
            ),
            meka_base::sandbox::WarnContext::InitialReadLevel,
        );
    }
    // Approvals have nowhere to ask from here: `oneshot_frontend` is built on a channel whose
    // receiver is dropped, so every approval request fails to send and the tool is refused. Say so
    // once, up front, rather than letting the run look like the model simply chose not to use its
    // tools.
    //
    // Against the switch the run actually starts with, which a resumed session brings with it,
    // rather than against the configured default.
    if start_approvals && start_permission != meka_base::permission::Permission::Unrestricted {
        tracing::warn!(
            "approvals are on but a one-shot run cannot prompt, so every call above the level is \
             refused; run at the `--permission` it needs"
        );
    }

    // Before the agent, because the agent resolves the row: a repin that has not landed yet would
    // build this run on the binding the session is leaving.
    commit_resume_repin(&store, &providers, session_id, repin, project_repin).await?;
    let agent = build_session_agent(&shared, SessionSpec {
        session_id,
        permission: shared_permission,
        frontend: oneshot_frontend,
        cwd,
        roots: meka_base::workspace::SharedRoots::new(
            config.request.additional_workspace_directories.clone(),
        ),
        read_only_roots: meka_base::workspace::SharedRoots::new(
            config.request.additional_readable_directories.clone(),
        ),
        // `--oneshot` prints one answer and exits; nothing reads a live gauge.
        context_tokens: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        context_overhead: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        context_window: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        project,
        resolved: None,
    })
    .await?;
    // After the agent, so a start the builder refused leaves the row at the level it had.
    record_resume_permission(&store, session_id, permission_to_record).await;
    let cancel = crate::host::CancelCell::default();
    // Whether a hangup or a termination told the run to leave, which it does through the exit path
    // below like an interrupted run, whenever the signal came.
    let signaled = Arc::new(std::sync::atomic::AtomicBool::new(false));
    install_interrupt_handler(
        cancel.clone(),
        agent.store(),
        {
            let tasks = agent.background_tasks();
            move || tasks.clone()
        },
        // The note is said in the screen's voice; here it is a log line, and reads as one.
        |note: &str| tracing::warn!("{line}", line = meka_base::text::as_log_line(note)),
        || {
            // Exits from inside the listener's task, so it never reaches the funnel in `main`
            // and has to release the grants itself.
            meka_base::sandbox::release_process_grants();
            std::process::exit(130);
        },
        {
            let signaled = Arc::clone(&signaled);
            move || {
                signaled.store(true, std::sync::atomic::Ordering::SeqCst);
                // The bound on the exit path below, which a call that ignores its stop would
                // otherwise hold past every budget on it.
                tokio::spawn(async {
                    tokio::time::sleep(SIGNALED_EXIT_BOUND).await;
                    tracing::warn!(
                        "the run did not leave within {bound} of the signal; exiting",
                        bound = meka_base::text::format_duration_words(SIGNALED_EXIT_BOUND)
                    );
                    // Exits from inside a task, so it never reaches the funnel in `main` and has
                    // to release the grants itself.
                    meka_base::sandbox::release_process_grants();
                    std::process::exit(130);
                });
            }
        },
    );
    // Admitted before the outcome claim below, which can wait on the MCP servers: a Ctrl+C in
    // that window has to reach the turn rather than be lost to an epoch sampled after it.
    let admission = cancel.admit();
    // The wait for background tasks below listens for a press through this, registered here
    // rather than at the wait: `notify_waiters` reaches only a waiter already registered, so a
    // press landing after the turn's token is gone and before the wait polls would otherwise be
    // dropped, and the run would sit out the task the press was meant to leave.
    let pressed = INTERRUPT_RELAY.pressed.notified();
    tokio::pin!(pressed);
    pressed.as_mut().enable();

    // A resume inherits whatever the last process left undelivered, and this turn is the only one
    // this run has. Joined to the prompt rather than appended as its own message, for the reason
    // `meka_tools::background::render_outcomes_riding` gives. The collection *after* the turn
    // stays: it reports what finished while this turn ran, which no turn is left to carry.
    let outcomes = if config.background.enabled {
        collect_background_outcomes(&agent, &store, session_id).await
    } else {
        Vec::new()
    };
    let input = input.riding(outcomes);

    // A failure is carried to the end rather than returned here. Everything below is the run's
    // exit path -- the wait for detached work, the outcome report, the registry detach, the MCP
    // shutdown -- and a turn that failed after detaching a command needs it as much as one that
    // succeeded: returning early dropped the runtime with the task parked at an await, so the
    // child process group ran on with nothing tracking it and its row stayed `running` until a
    // later open swept it to `interrupted`.
    let (turn_error, outcome) = match run_turn_interruptible(
        &shared,
        &cancel,
        admission,
        &agent,
        &mut session_id,
        &mut messages,
        input,
    )
    .await
    {
        Ok(outcome) => (None, Some(outcome)),
        // Kept as the run's error, so the process leaves with 130 the way every host does on a
        // Ctrl+C, rather than with 0 over a partial answer. The report below still goes out for it.
        Err(error @ meka_base::error::MekaError::Interrupted) => {
            tracing::warn!("interrupted");
            (Some(error), None)
        }
        Err(error) => (Some(error), None),
    };
    let interrupted = matches!(turn_error, Some(meka_base::error::MekaError::Interrupted));
    // The answer goes out for a turn that ended, whichever way, an interrupt included: what the
    // model had written by then is still its answer, and the exit code says the rest. A failed
    // turn is reported on stderr and by the exit code alone, because an answer beside it would
    // read as one.
    // A stdout that would not take the answer is reported at the end, with the turn's own error,
    // so the teardown below still runs: returning here would leave background process groups
    // running untracked and the MCP servers unstopped.
    let mut write_error: Option<anyhow::Error> = None;
    if json_frontend.is_none() && (turn_error.is_none() || interrupted) {
        if let Err(error) = print_answer(&plain_frontend.answer()) {
            write_error = Some(error);
        }
        // The JSON report carries the stop reason; the plain answer alone would read as complete.
        if plain_frontend.answered_nothing() {
            tracing::warn!("the model returned no answer");
        }
        match outcome.as_ref().map(|outcome| outcome.stop_reason) {
            Some(StopReason::MaxTokens) => {
                tracing::warn!(
                    "the answer stopped at the model's output limit and may be cut short"
                );
            }
            Some(StopReason::ContextWindow) => {
                tracing::warn!(
                    "the answer stopped at the model's context window and may be cut short"
                );
            }
            Some(StopReason::Refusal) => tracing::warn!("the model declined to answer"),
            Some(StopReason::ContentFilter) => {
                tracing::warn!("a content filter stopped the answer, which may be cut short");
            }
            Some(StopReason::Unknown) => {
                tracing::warn!("the answer stopped for a reason Meka does not recognize");
            }
            Some(StopReason::EndTurn | StopReason::ToolUse) | None => {}
        }
    }
    // The report goes out for a turn that ended, whichever way, an interrupt included: its
    // `stop_reason` says so, and the exit code says so again. A failed turn is reported on stderr
    // and by the exit code alone, because an object beside it would read as an answer.
    if let Some(frontend) = &json_frontend
        && (turn_error.is_none() || interrupted)
    {
        let events = std::mem::take(&mut *meka_base::sync::lock(&frontend.events));
        let report = assemble_report(events, outcome, session_id, agent.profile());
        match crate::render::write_stdout_line(&serde_json::to_string(&report)?) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => {}
            Err(error) => {
                write_error =
                    Some(anyhow::Error::new(error).context("the report did not reach stdout"));
            }
        }
    }

    let mut wait_interrupted = false;
    // A one-shot run exits with the turn, so there is no later turn to deliver an outcome into.
    // Waiting here degrades a background call into a slow synchronous one, which is a worse deal
    // than the agent asked for but an honest one; exiting instead would leave a promise nothing can
    // keep, and kill the work halfway through besides.
    // Not after a Ctrl+C: the press that cut the turn short means the run is over, and the tasks
    // are stopped by the release below rather than waited on for another press.
    if config.background.enabled
        && !interrupted
        && let Some(id) = session_id
    {
        let outstanding = agent.background_tasks().running_count(id).await;
        if outstanding > 0 {
            tracing::info!(
                "waiting for {outstanding} background task(s) before exiting; a one-shot run has no \
                 later turn to report them in"
            );
            // Raced against Ctrl+C: a one-shot has no screen loop and no per-turn signal listener
            // by this point, so an unbounded await would ignore the key for as long as
            // a task ran. The outcomes collected just below still report whatever did
            // finish.
            let tasks = agent.background_tasks();
            tokio::select! {
                _ = tasks.wait_for_session(id) => {}
                _ = &mut pressed => {
                    tracing::warn!("stopped waiting for background tasks");
                    wait_interrupted = true;
                }
            }
        }
        // Collected unconditionally, not only when this process started something. Resuming a
        // session sweeps whatever the *last* process left running into `interrupted`, and without
        // this a one-shot resume would answer the prompt and exit while that report sat
        // undelivered.
        //
        // Ungated, unlike the claim before the turn: this one is printed for the human on the way
        // out, so whether a turn could start is not a question about it.
        let outcomes = match session_id {
            Some(id) => meka_tools::background::claim_outcomes_now(&store, id).await,
            None => Vec::new(),
        };
        if !outcomes.is_empty() {
            // Printed rather than delivered as a turn: the agent's answer has already been given
            // and the process is on its way out, so this is for the human reading the output.
            meka_base::streams::write_stderr(meka_tools::background::render_outcomes(&outcomes));
        }
    }

    if let Some(id) = session_id {
        tracing::info!("leaving session {id}");
    }

    // The release the screen makes on its way out, on every exit here too: without it a Ctrl+C
    // during the wait above leaves the tasks it was waiting on running untracked, with their rows
    // saying `running` until a later open sweeps them. It also detaches the registry this path
    // attached to the manager when the agent was built, rather than leaving the cycle for the
    // process teardown.
    let stopped = crate::host::release_agent(&agent, &cancel, mcp_manager.as_ref()).await;
    if stopped > 0 {
        // A warning, not a signpost: the tasks were stopped short and their results are not coming.
        tracing::warn!(
            "stopping {tasks}",
            tasks = meka_base::text::counted(stopped as u64, "background task", "background tasks")
        );
        // Waited for, not just signaled, for the reason the screen gives: the process leaves
        // through `exit` right after this, which polls no task again, so a cancel alone would
        // kill nothing. Bounded, since canceling only asks.
        if let Some(id) = session_id
            && tokio::time::timeout(
                crate::host::terminal::BACKGROUND_EXIT_GRACE,
                agent.background_tasks().wait_for_session(id),
            )
            .await
            .is_err()
        {
            tracing::warn!(
                "background tasks did not stop in time; their rows are swept on the next open"
            );
        }
    }
    drop(agent);

    if let Some(manager) = mcp_manager {
        shutdown_mcp_manager(manager).await;
    }

    if let Some(error) = turn_error {
        return Err(error.into());
    }
    if let Some(error) = write_error {
        return Err(error);
    }
    // A press that ended the wait for background tasks, or a signal after the turn ended, during
    // that wait or the way out, still told the run to leave, and the status says so.
    if wait_interrupted || signaled.load(std::sync::atomic::Ordering::SeqCst) {
        return Err(meka_base::error::MekaError::Interrupted.into());
    }

    Ok(())
}

#[cfg(test)]
mod tests;
