//! Turning tool calls into tool results: resolution, approval, the background hand-off, and the
//! call itself.

use super::*;

/// The arguments an approval prompt is shown, which is not quite the arguments the tool receives.
///
/// `background` is Meka's own parameter, spliced by the registry into the schema of every tool that
/// can run in the background and taken out again before dispatch so no tool sees a key it never
/// advertised. It is also the argument that
/// decides whether the call detaches and outlives the turn, so a prompt that showed everything
/// except that would be asking about a different call than the one about to run.
pub(super) fn approval_input(input: &serde_json::Value, detach: bool) -> serde_json::Value {
    let mut shown = input.clone();
    if detach && let Some(fields) = shown.as_object_mut() {
        fields.insert("background".to_string(), serde_json::Value::Bool(true));
    }
    shown
}

/// What the loop resolved: the call's id, its tool's name and its arguments as the model sent
/// them.
pub(super) struct ResolvedCall<'a> {
    pub(super) tool_call_id: &'a str,
    pub(super) name: &'a str,
    pub(super) input: &'a serde_json::Value,
    /// What the model sent when it was not arguments, which refuses the call.
    pub(super) unparsed: Option<&'a meka_base::conversation::UnparsedArguments>,
}

/// What announcing a call's end takes that its result block does not hold, kept from its run
/// until its result is settled; see [`Agent::announce_completions`].
pub(super) struct PendingCompletion {
    pub(super) name: String,
    pub(super) metadata: Option<meka_base::ports::ToolOutputMetadata>,
}

/// Which door a resolved call comes through; see [`Agent::run_admitted_call`].
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum CallDoor {
    /// Inline dispatch: every door, and a `background: true` is honored.
    Dispatch,
    /// A checkpoint tool: every door, and a `background: true` is stripped, since a checkpoint
    /// tool runs inline whatever the model asked.
    Checkpoint,
    /// The checkpoint's own `context_replace`, which no level refuses: it performs no action, it
    /// hands the summary back, and asking the user to approve the checkpoint's own conclusion
    /// would let a denial silently drop the compaction to the fallback summarizer.
    CheckpointSubmission,
}

impl Agent {
    /// What a screen draws of `output` beyond its words, as its result records it and the
    /// announcement of its end carries it: how a command ended, the change a call made, the task
    /// a call that went to the background became, and the list a checklist call left, as the
    /// batch left it, since the batch has run by the time a result is recorded. The one place a
    /// result's display is made, for the turn and the checkpoint alike. A change is worked out on a
    /// blocking thread, since diffing two large texts can take up to the diff's timeout.
    pub(super) async fn result_display(
        &self,
        name: &str,
        output: &meka_tools::ToolOutput,
    ) -> Option<meka_base::conversation::ResultDisplay> {
        let mut display = match output.metadata.clone() {
            Some(metadata @ meka_base::ports::ToolOutputMetadata::Diff { .. }) => {
                match tokio::task::spawn_blocking(move || metadata.display()).await {
                    Ok(display) => display,
                    Err(error) => {
                        tracing::warn!("failed to work out the change a call made: {error}");
                        meka_base::conversation::ResultDisplay::default()
                    }
                }
            }
            Some(metadata) => metadata.display(),
            None => meka_base::conversation::ResultDisplay::default(),
        };
        if !output.is_error && meka_tools::checklist::changes_the_list(name) {
            display.checklist = Some(self.cells.checklist.get().items);
        }
        display.recorded()
    }

    /// `loaded` is the deferred tools the model has loaded, which the door holds each call to; see
    /// [`meka_tools::ToolRegistry::call_runs_as`]. The third value names the calls whose result the
    /// `scratchpad` redirect leaves inline: a word about the call rather than the tool's output, or
    /// a result its tool keeps there; see [`meka_tools::ToolOutput::is_output`]. The fourth is what
    /// announcing each call's end takes beside its result, in the order of the results, for
    /// [`Self::announce_completions`] once they are settled.
    pub(super) async fn execute_tool_calls(
        &self,
        assistant_message: &Message,
        loaded: &[String],
        attribution: &meka_provider::Attribution,
        cancellation: CancellationToken,
    ) -> (
        Vec<ContentBlock>,
        Vec<meka_provider::ToolDuration>,
        Vec<String>,
        Vec<PendingCompletion>,
    ) {
        // Emit tool-call indicators in source order. The streaming path already emitted these as
        // `ToolUseEnd` events; this loop only fires for the blocking provider path. Serial so
        // concurrent execution below can't interleave indicators.
        let mut planned: Vec<(&str, &str, &serde_json::Value, Option<&_>)> = Vec::new();
        for block in &assistant_message.content {
            if let ContentBlock::ToolUse {
                id,
                name,
                input,
                unparsed,
                ..
            } = block
            {
                if !self.options.streaming {
                    let display_summary = unparsed
                        .is_none()
                        .then(|| meka_tools::resolve_primary_param(name, input))
                        .flatten();
                    self.cells
                        .events
                        .emit(EngineEvent::ToolCallStarted {
                            id: id.clone(),
                            name: name.clone(),
                            input: input.clone(),
                            display_summary,
                            unparsed: unparsed.clone(),
                        })
                        .await;
                }
                planned.push((id, name, input, unparsed.as_ref()));
            }
        }

        // Dispatch concurrently. `join_all` preserves input ordering so the i-th output corresponds
        // to the i-th planned call.
        let futures = planned.iter().map(|&(id, name, input, unparsed)| {
            let cancellation = cancellation.clone();
            async move {
                let started = std::time::Instant::now();
                let output = self
                    .resolve_and_execute_tool(
                        ResolvedCall {
                            tool_call_id: id,
                            name,
                            input,
                            unparsed,
                        },
                        loaded,
                        attribution,
                        cancellation,
                    )
                    .await;
                (output, started.elapsed())
            }
        });
        let outputs = futures::future::join_all(futures).await;

        // Serial pass to accumulate scratchpad hints and build ToolResult blocks in source order,
        // with what announcing each call's end takes beside its result.
        let mut results = Vec::with_capacity(planned.len());
        let mut durations = Vec::with_capacity(planned.len());
        let mut inline_results = Vec::new();
        let mut pending = Vec::with_capacity(planned.len());
        for ((id, name, ..), (output, elapsed)) in planned.into_iter().zip(outputs) {
            let (id, name) = (id.to_string(), name.to_string());
            if !output.is_output {
                inline_results.push(id.clone());
            }
            durations.push(meka_provider::ToolDuration {
                name: name.clone(),
                elapsed,
            });
            if output.spill_hint != meka_tools::SpillHint::default() {
                self.scratchpad_hints
                    .write()
                    .await
                    .insert(id.clone(), output.spill_hint.clone());
            }
            let display = self.result_display(&name, &output).await;
            pending.push(PendingCompletion {
                name,
                metadata: output.metadata,
            });
            results.push(ContentBlock::ToolResult {
                tool_use_id: id,
                content: output.content,
                is_error: output.is_error,
                display,
            });
        }

        (results, durations, inline_results, pending)
    }

    /// Announce the end of each of a round's calls, in the order the model wrote them, with what
    /// its settled result holds, so every surface is told what the conversation records; then the
    /// checklist once, if a `checklist_*` call changed it. `results` are the round's results once
    /// [`meka_tools::scratchpad::save_explicit_scratchpad_results`] and
    /// [`meka_tools::scratchpad::persist_oversized_results`] have settled them, and `pending`
    /// what [`Self::execute_tool_calls`] kept beside each, in the same order. Called before the
    /// next request is sent, so ACP's `tool_call_update` reaches the editor before the next
    /// reply's text streams.
    pub(super) async fn announce_completions(
        &self,
        results: &[ContentBlock],
        pending: Vec<PendingCompletion>,
    ) {
        let mut checklist_fired = false;
        for (result, PendingCompletion { name, metadata }) in results.iter().zip(pending) {
            let ContentBlock::ToolResult {
                tool_use_id,
                content,
                is_error,
                display,
            } = result
            else {
                continue;
            };
            if meka_tools::checklist::changes_the_list(&name) {
                checklist_fired = true;
            }
            self.cells
                .events
                .emit(EngineEvent::ToolCallCompleted {
                    id: tool_use_id.clone(),
                    name,
                    is_error: *is_error,
                    content: content.clone(),
                    metadata,
                    display: display.clone(),
                })
                .await;
        }
        if checklist_fired {
            let state = self.cells.checklist.get();
            // Suppress re-renders for edits that change nothing. Drop the guard before awaiting
            // the emit. A list emptied by its last disposition is a change like any other: every
            // surface clears or says so on an empty one.
            let changed = {
                let mut last = self.last_rendered_checklist.write().await;
                let shown = last.clone().unwrap_or_default();
                let changed = !state.shows_the_same_items(&shown);
                if changed {
                    *last = Some(state.clone());
                }
                changed
            };
            if changed {
                self.cells
                    .events
                    .emit(EngineEvent::ChecklistUpdated { items: state.items })
                    .await;
            }
        }
    }

    /// Resolve a round's call by its name and run it through [`Self::run_admitted_call`], a panic
    /// anywhere in either answered as the call's failure ([`catch_tool_panic`]).
    ///
    /// A call that stands for another (`tool_call`) is that call from here on, under its own id:
    /// replaced ahead of the catch and the lookup, so every door below, the level, the arguments,
    /// the approval, the background hand-off and the advisory, is the named tool's and runs once,
    /// and a panic is told as that tool's. A call the registry refuses for a step it skipped is
    /// answered here, ahead of every door: the tool it reached is counted, as it is for a call
    /// its level refuses, and nothing else of it happens. The record and every surface keep the
    /// call as the model sent it: both are told of it ahead of this.
    pub(super) async fn resolve_and_execute_tool(
        &self,
        call: ResolvedCall<'_>,
        loaded: &[String],
        attribution: &meka_provider::Attribution,
        cancellation: CancellationToken,
    ) -> meka_tools::ToolOutput {
        let meka_tools::RunsAs { named, refusal } = self
            .tool_registry
            .call_runs_as(call.name, call.input, loaded);
        let named = named.map(|named| (named.name, named.arguments()));
        let call = match &named {
            Some((name, input)) => ResolvedCall {
                name,
                input,
                ..call
            },
            None => call,
        };
        if let Some(refusal) = refusal {
            // A conversation read back cannot tell a call refused here from one that ran, so
            // both count as the tool the call reached.
            self.note_tool_called(call.name);
            return meka_tools::ToolOutput::failed(refusal);
        }
        catch_tool_panic(
            call.name,
            self.resolve_and_run(call, attribution, cancellation),
        )
        .await
    }

    /// [`Self::resolve_and_execute_tool`] without the replacement and the catch.
    async fn resolve_and_run(
        &self,
        call: ResolvedCall<'_>,
        attribution: &meka_provider::Attribution,
        cancellation: CancellationToken,
    ) -> meka_tools::ToolOutput {
        let name = call.name;
        let tool = match self.tool_registry.find(name) {
            meka_tools::Found::Active(tool) | meka_tools::Found::Deferred(tool) => tool,
            // Registered but not on this wire: a model that saw the schema on an earlier profile
            // may still ask for it after the session moved.
            meka_tools::Found::Rejected => {
                return meka_tools::ToolOutput::failed(meka_tools::rejected_name_refusal(name));
            }
            meka_tools::Found::Nothing => return self.unknown_tool(name).await,
        };
        self.run_admitted_call(&tool, call, attribution, cancellation, CallDoor::Dispatch)
            .await
    }

    /// The answer to a call of `name`, which no tool the model can reach has: that its server is
    /// not connected, or that the tool is unknown, with the nearest names the model is offered.
    async fn unknown_tool(&self, name: &str) -> meka_tools::ToolOutput {
        if let Some(reason) = self.tool_registry.server_reason(name).await {
            return meka_tools::ToolOutput::failed(reason);
        }
        // Namespaced MCP names are long and easy to mangle, and the commonest slip is dropping
        // the `mcp__<server>__` prefix entirely, which no amount of re-reading the catalog
        // fixes if the reply is a bare "unknown". Among the names a load's own hint may
        // suggest, so neither points at a tool this door refuses for its delivery.
        let offered = self.tool_registry.offered_tool_names();
        let hint = meka_tools::did_you_mean_hint(name, offered.iter().map(String::as_str));
        meka_tools::ToolOutput::failed(format!("unknown tool '{name}'.{hint}"))
    }

    /// Run one call the loop has resolved to `tool`, through every door in order: the level read
    /// at the enforcement site, `admit_tool_call`, `admit_arguments`, the tool's own refusal at
    /// that level, the approval prompt, then the tool itself, and the schema advisory on the way
    /// back. The one sequence for inline dispatch and the checkpoint turn, so a door added here is
    /// a door both have; a copy per caller is a door one of them forgets.
    ///
    /// Nothing ahead of the tool's own `execute` awaits for a tool at the level of the checklist
    /// tools, and `execute_tool_calls` polls a message's calls in source order, which is what lets
    /// `SharedChecklist::in_turn_order` queue them in that order; an await added to this prelude
    /// would have to keep it.
    ///
    /// Each door runs it under [`catch_tool_panic`]: a round's call with its resolution, a
    /// checkpoint's call alone.
    pub(super) async fn run_admitted_call(
        &self,
        tool: &Arc<dyn meka_tools::Tool>,
        call: ResolvedCall<'_>,
        attribution: &meka_provider::Attribution,
        cancellation: CancellationToken,
        door: CallDoor,
    ) -> meka_tools::ToolOutput {
        let ResolvedCall {
            tool_call_id,
            name,
            input,
            unparsed,
        } = call;
        // Ahead of every refusal, as Claude Code records a call once its tool is found, and ahead
        // of the run, so a sub-agent the call spawns names it too. Not the checkpoint's own
        // submission: that is the compaction handing back its summary, which Claude Code's
        // compaction writes as text and never lists.
        if !matches!(door, CallDoor::CheckpointSubmission) {
            self.note_tool_called(name);
        }
        // Read at the enforcement site, so a level cycled or a switch toggled during dispatch
        // means the next call rather than a snapshot captured earlier in the loop.
        let permission = self.cells.permission.get();
        let admission = match door {
            CallDoor::Dispatch | CallDoor::Checkpoint => self.tool_registry.admission_of(
                name,
                &**tool,
                permission,
                self.cells.permission.approvals(),
            ),
            CallDoor::CheckpointSubmission => meka_tools::Admission::Run,
        };
        if let meka_tools::Admission::Refuse(refusal) = admission {
            return *refusal;
        }
        // Scope the id across both dispatch paths, so a tool that has to correlate itself with the
        // client's view of this call (`agent_spawn`, routing its sub-agent's activity back into
        // the tool call already on screen) can read it without every other tool's signature
        // growing a parameter it ignores.
        //
        // The session id rides alongside for the same reason, so an MCP `tools/call` can name the
        // conversation it came from. `run_turn` populates `cells.session_id` before the tool loop,
        // so this is only `None` on paths that never established a session.
        let session_id = self.cells.session_id.get();
        let definition = tool.definition();
        let schema = &definition.parameters;

        let (input, detach) =
            match meka_tools::admit_arguments(&**tool, &definition, input, unparsed) {
                Ok(admitted) => admitted,
                Err(refusal) => return refusal,
            };
        let input = &input;
        // A checkpoint tool runs inline whatever the model asked: the flag is stripped like
        // everywhere else and not honored, since a task outliving the checkpoint would report
        // into a conversation the summary has replaced. A detaching call's tool has a start step,
        // `admit_arguments` having refused the flag on any other.
        let detachable = tool
            .as_detachable()
            .filter(|_| detach && matches!(door, CallDoor::Dispatch));
        let detach = detachable.is_some();

        // A call that cannot detach is refused here, ahead of the approval prompt: the session,
        // the ceiling and the slot are known now, so asking first would put a question whose answer
        // could not matter. What the tool's own start step refuses comes after approval, as it
        // would for the call inline.
        if detach && let Err(refusal) = self.admit_detach(session_id).await {
            return refusal;
        }

        if matches!(admission, meka_tools::Admission::Ask) {
            // The same rule for the tool's own doors: an approved call runs at the level, so a
            // refusal the level already decides (the shell with nothing to confine it, a write
            // outside the roots) is returned here rather than asked about and then made anyway.
            if let Some(refusal) = tool.refusal_at_level(permission, input).await {
                return refusal;
            }
            // Approval resolves *before* a detach, never inside it. A prompt surfacing minutes
            // after the turn that caused it, with nothing on screen to explain it, is worse than
            // the round trip it would save.
            //
            // A checkpoint's call was never announced: the compaction tells each call as it
            // finishes, under the id its caller resolved the call by. Its own submission is no
            // call the compaction tells, and no level asks about it.
            let prompted = match door {
                CallDoor::Dispatch => Some(PromptedCall::Announced(tool_call_id.to_string())),
                CallDoor::Checkpoint => Some(PromptedCall::Unannounced(tool_call_id.to_string())),
                CallDoor::CheckpointSubmission => None,
            };
            if let Some(denial) = self
                .request_approval(prompted, name, input, detach, &cancellation)
                .await
            {
                return denial;
            }
        }

        let mut output = if let Some(detachable) = detachable {
            self.start_background_call(
                tool,
                detachable,
                tool_call_id,
                name,
                input,
                session_id,
                attribution,
                cancellation,
            )
            .await
        } else {
            Self::run_tool(&**tool, input, meka_tools::ToolContext {
                session_id,
                tool_call_id: Some(tool_call_id.to_string()),
                prompt_id: attribution.prompt_id,
                events: Arc::clone(&self.cells.events),
                asks: Arc::clone(&self.cells.asks),
                files: Arc::clone(&self.cells.files),
                cancellation,
                task_id: None,
            })
            .await
        };
        if let Some(advisory) = self.schema_advisory(name, input, schema, !output.is_error) {
            output.push_note(advisory);
        }
        output
    }

    /// The advisory to append to this call's result when it carries arguments the tool's
    /// advertised schema does not declare ([`meka_tools::schema_disagreement`]), or `None`.
    ///
    /// Emitted at most once per tool per process. The result stays in the conversation, so
    /// repeating it buys nothing and costs context on every subsequent call.
    ///
    /// `ran` gates only the *bookkeeping*: a call that never executed (an interactive permission
    /// denial, say) still gets the advisory, but must not spend the tool's one slot, or the retry
    /// after the user grants permission would be the silent call this exists to prevent.
    pub(super) fn schema_advisory(
        &self,
        name: &str,
        input: &serde_json::Value,
        schema: &serde_json::Value,
        ran: bool,
    ) -> Option<String> {
        let advisory = meka_tools::schema_disagreement(input, schema)?;
        if !ran {
            return Some(advisory);
        }
        let first_time =
            meka_base::sync::lock(&self.schema_advisories_sent).insert(name.to_string());
        first_time.then_some(advisory)
    }

    /// Ask the user to approve one call the approvals switch submitted. `None` means run it;
    /// `Some` is the result to return instead.
    ///
    /// Split out of the dispatch path so approval can be settled *before* a `background` call
    /// detaches. Left inline, the prompt would surface minutes later with nothing on screen to
    /// explain what it belonged to.
    pub(super) async fn request_approval(
        &self,
        tool_call: Option<PromptedCall>,
        name: &str,
        input: &serde_json::Value,
        detach: bool,
        cancellation: &CancellationToken,
    ) -> Option<meka_tools::ToolOutput> {
        let primary_param = meka_tools::resolve_primary_param(name, input);
        let outcome = self
            .cells
            .asks
            .approve(PermissionRequest {
                tool_name: name.to_string(),
                primary_param,
                input: approval_input(input, detach),
                cancellation: cancellation.clone(),
                tool_call,
            })
            .await;
        // A denial or a cancellation at the prompt is a person's decision about the call, not
        // Meka's verdict on it, so neither reads under the failure label (see
        // `ToolOutput::failed`).
        match outcome {
            PermissionOutcome::Allow => None,
            PermissionOutcome::Deny => Some(meka_tools::ToolOutput::text(
                "User denied tool execution.".to_string(),
                true,
            )),
            PermissionOutcome::Canceled => Some(meka_tools::ToolOutput::text(
                "Approval request was canceled.".to_string(),
                true,
            )),
        }
    }

    /// Whether a detached call can start at all: a session to report into, a ceiling above zero,
    /// and a free slot under it. `Ok` carries the session; `Err` is the result the model gets
    /// instead.
    ///
    /// One predicate for the two doors that ask it, the approval prompt and the start itself, so
    /// the user is never asked about a call that cannot detach. The slot check here is a
    /// preview: [`crate::Runs::reserve`] is the atomic
    /// claim, and both refuse in the same words.
    pub(super) async fn admit_detach(
        &self,
        session_id: Option<Uuid>,
    ) -> std::result::Result<Uuid, meka_tools::ToolOutput> {
        let Some(session_id) = session_id else {
            return Err(meka_tools::ToolOutput::failed(
                "background calls need a session to report back into. Run this one normally, \
                 without `background`.",
            ));
        };
        if self.background_max_tasks == 0 {
            return Err(meka_tools::ToolOutput::failed(
                "background calls are disabled on this installation. Run this one normally, \
                 without `background`.",
            ));
        }
        match self.runs.count(session_id).await {
            Ok(held) if held >= self.background_max_tasks => {
                Err(background_limit_refusal(self.background_max_tasks))
            }
            Ok(_) => Ok(session_id),
            Err(refused) => Err(meka_tools::ToolOutput::from_error(&refused)),
        }
    }

    /// Detach one call: record it, start it, hand its run to the session's [`crate::Runs`], and
    /// hand the model the started answer instead of a result.
    ///
    /// The row is written before the start step, so a process that dies anywhere after leaves a
    /// `running` row the sweep retires rather than work, or a worker's session, nobody recorded.
    /// The start step runs under the turn's token, so a turn interrupted while the call starts
    /// interrupts the call; that, a refusal from the start step, or a panic in it withdraws the
    /// row and frees the slot, and the call reads as an inline call's would. The run gets a
    /// **fresh** token rather than the turn's. Sharing the turn's would kill the task the instant
    /// the turn ended, which is the whole thing this exists to avoid; the cost is that Ctrl+C no
    /// longer reaches it, which is why `task_cancel` and the second-press escalation exist.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn start_background_call(
        &self,
        tool: &Arc<dyn meka_tools::Tool>,
        detachable: &dyn meka_tools::Detachable,
        tool_call_id: &str,
        name: &str,
        input: &serde_json::Value,
        session_id: Option<Uuid>,
        attribution: &meka_provider::Attribution,
        turn_cancellation: CancellationToken,
    ) -> meka_tools::ToolOutput {
        let prompt_id = attribution.prompt_id;
        let session_id = match self.admit_detach(session_id).await {
            Ok(session_id) => session_id,
            Err(refusal) => return refusal,
        };
        let label =
            meka_tools::resolve_primary_param(name, input).unwrap_or_else(|| name.to_string());
        let task = meka_base::task::BackgroundTask {
            id: Uuid::new_v4().to_string(),
            session_id,
            tool: name.to_string(),
            label,
            status: meka_base::task::TaskStatus::Running,
            outcome: None,
            scratchpad_entry: None,
            started_at: self.store.clock().now(),
            finished_at: None,
            announced_at: None,
            delivered_at: None,
            subagent_id: None,
        };
        // Claim a slot before anything else. Atomic against the sibling calls in this same
        // assistant message, which `execute_tool_calls` dispatches concurrently: a
        // count-then-register would let four calls all read "zero running" and every one of
        // them start.
        let cancellation = CancellationToken::new();
        match self
            .runs
            .reserve(
                &task.id,
                session_id,
                cancellation.clone(),
                self.background_max_tasks,
            )
            .await
        {
            Ok(true) => {}
            Ok(false) => return background_limit_refusal(self.background_max_tasks),
            Err(refused) => return meka_tools::ToolOutput::from_error(&refused),
        }
        if let Err(error) = self
            .store
            .background_store()
            .start_background_task(&task)
            .await
        {
            // Hand the slot back, or a failed start would shrink the ceiling for the session's
            // lifetime.
            self.runs.withdraw(&task.id).await;
            return meka_tools::ToolOutput::failed(format!(
                "could not record the background task: {error}"
            ));
        }

        // Published for the call's `Asks` and `Files` as well as passed to the tool: a delegated
        // `fs/*` or elicitation must race the token the work runs under, not the session's current
        // turn. See `meka_base::ports::scope_call_cancellation`.
        let context = |cancellation: CancellationToken| meka_tools::ToolContext {
            session_id: Some(session_id),
            tool_call_id: Some(tool_call_id.to_string()),
            prompt_id,
            events: Arc::clone(&self.cells.events),
            asks: Arc::clone(&self.cells.asks),
            files: Arc::clone(&self.cells.files),
            cancellation,
            task_id: Some(task.id.clone()),
        };
        let begun = async {
            use std::ops::ControlFlow;
            let started = meka_base::ports::scope_call_cancellation(
                turn_cancellation.clone(),
                detachable.start(input.clone(), &context(turn_cancellation.clone())),
            )
            .await;
            match started {
                Ok(meka_tools::Started::Running(running)) if !turn_cancellation.is_cancelled() => {
                    ControlFlow::Continue(running)
                }
                // Stopped while it started, by a start step that did not wait on the stop: the
                // run sees it at once and settles what the start began, as it would inline.
                Ok(meka_tools::Started::Running(running)) => ControlFlow::Break(
                    meka_base::ports::scope_call_cancellation(
                        turn_cancellation.clone(),
                        running.run(context(turn_cancellation.clone())),
                    )
                    .await,
                ),
                Ok(meka_tools::Started::Answered(output)) => ControlFlow::Break(Ok(output)),
                Err(error) => ControlFlow::Break(Err(error)),
            }
        };
        // A panic is caught here only to take the row and the slot with it, and carried on to the
        // door's catch, which words it as it words any tool's.
        use futures::FutureExt;
        let running = match std::panic::AssertUnwindSafe(begun).catch_unwind().await {
            Ok(std::ops::ControlFlow::Continue(running)) => running,
            Ok(std::ops::ControlFlow::Break(result)) => {
                self.withdraw_background_call(&task.id).await;
                return Self::tool_result(&**tool, result);
            }
            Err(panic) => {
                self.withdraw_background_call(&task.id).await;
                std::panic::resume_unwind(panic);
            }
        };
        let subagent = running.subagent;
        // A failed write is a warning: the model holds the sub-agent's id from the answer below
        // either way, and what goes without the link is the listings' word on which task runs it.
        // The run's record carries the link only once the row does, so it says what the row says.
        let mut started = task.clone();
        if let Some(subagent) = subagent {
            match self
                .store
                .background_store()
                .record_task_subagent(&task.id, subagent)
                .await
            {
                Ok(()) => started.subagent_id = Some(subagent),
                Err(error) => {
                    let task_id = &task.id;
                    tracing::warn!("failed to record the sub-agent of task {task_id}: {error}");
                }
            }
        }

        let requested_entry = meka_tools::scratchpad::requested_entry(input).map(str::to_string);
        let inherited_names = self.tool_registry.inherited_scratchpad_names();
        let context = context(cancellation);
        self.runs
            .detach(crate::Run {
                task: started,
                tool: Arc::clone(tool),
                work: running,
                context,
                store: self.store.clone(),
                requested_entry,
                inherited_names,
            })
            .await;

        let mut notice = meka_tools::background::started_notice(
            task.short_id(),
            &meka_tools::background::shown_label(&task),
        );
        if let Some(subagent) = subagent {
            notice.push_str(&format!(" It runs sub-agent {subagent}."));
            if self.tool_registry.get("agent_steer").is_some() {
                notice.push_str(" Use `agent_steer` to message it.");
            }
        }
        if self.tool_registry.get("task_list").is_some() {
            notice.push_str(" Use `task_list` for status.");
        }
        if self.tool_registry.get("task_cancel").is_some() {
            notice.push_str(" Use `task_cancel` to stop it.");
        }
        meka_tools::ToolOutput {
            metadata: Some(meka_base::ports::ToolOutputMetadata::BackgroundStarted {
                task: task.id,
                subagent,
            }),
            ..meka_tools::ToolOutput::text(notice, false)
        }
    }

    /// Undo the record of a call whose start step did not start it: its row goes and its slot is
    /// freed, so the call leaves no task behind.
    async fn withdraw_background_call(&self, task_id: &str) {
        if let Err(error) = self
            .store
            .background_store()
            .withdraw_background_task(task_id)
            .await
        {
            tracing::warn!("failed to withdraw background task {task_id}: {error}");
        }
        self.runs.withdraw(task_id).await;
    }

    /// Invoke a tool and turn what it returned into the output the model reads; see
    /// [`Self::tool_result`].
    pub(super) async fn run_tool(
        tool: &dyn meka_tools::Tool,
        input: &serde_json::Value,
        context: meka_tools::ToolContext,
    ) -> meka_tools::ToolOutput {
        Self::tool_result(tool, tool.execute(input.clone(), context).await)
    }

    /// Turn what `tool` returned into the output the model reads, marking the tool's output
    /// ([`meka_tools::ToolOutput::is_output`]): a result it returned, or a failure it reports
    /// when it says its failures are its output, unless it keeps its result inline. This is the one
    /// door a tool's result comes through, inline, from a start step that refused, and from a run
    /// in the background, so the mark is set here and nowhere else.
    pub(super) fn tool_result(
        tool: &dyn meka_tools::Tool,
        result: Result<meka_tools::ToolOutput>,
    ) -> meka_tools::ToolOutput {
        match result {
            Ok(output) => said_even_when_empty(&tool.definition().name, meka_tools::ToolOutput {
                is_output: !tool.keeps_result_inline()
                    && (!output.is_error || tool.reports_failure_as_output()),
                // A failed call changed nothing, whatever it reports, and every host's completion
                // event is built from what leaves here. How a command ended is a fact about the
                // failure itself and stays.
                metadata: match output.metadata {
                    Some(meka_base::ports::ToolOutputMetadata::Diff { .. }) if output.is_error => {
                        None
                    }
                    metadata => metadata,
                },
                ..output
            }),
            Err(MekaError::Interrupted) => {
                meka_tools::ToolOutput::failed("the call was interrupted")
            }
            Err(error) => meka_tools::ToolOutput::from_error(&error),
        }
    }
}

/// `call`, a call to `name` on its way through a door, with a panic in it answered as the call's
/// failure, as a background run's panic fails its outcome. The caller's `tool_use` is already in
/// memory, so a panic that took the turn's or the compaction's task down would leave the
/// conversation ending on a call with no result, which every later request is rejected for.
pub(super) async fn catch_tool_panic(
    name: &str,
    call: impl std::future::Future<Output = meka_tools::ToolOutput>,
) -> meka_tools::ToolOutput {
    use futures::FutureExt;
    match std::panic::AssertUnwindSafe(call).catch_unwind().await {
        Ok(output) => output,
        Err(_) => {
            tracing::error!("tool '{name}' panicked");
            meka_tools::ToolOutput::failed(format!("the tool '{name}' panicked while running."))
        }
    }
}

/// A result with nothing in it, said as one: an empty result at the end of a request reads to
/// the model as the end of its turn, and a wire may reject the empty text block it would be.
fn said_even_when_empty(name: &str, output: meka_tools::ToolOutput) -> meka_tools::ToolOutput {
    let empty = output.content.iter().all(|item| {
        matches!(item, meka_base::conversation::ToolResultContent::Text { text } if meka_base::text::is_blank(text))
    });
    if !empty {
        return output;
    }
    meka_tools::ToolOutput {
        content: vec![meka_base::conversation::ToolResultContent::Text {
            text: format!("{name} returned no output."),
        }],
        ..output
    }
}

/// The refusal for a session whose background tasks are at the ceiling, worded once for the
/// preview in [`Agent::admit_detach`] and the claim in [`Agent::start_background_call`].
fn background_limit_refusal(max_tasks: usize) -> meka_tools::ToolOutput {
    meka_tools::ToolOutput::failed(format!(
        "{max_tasks} background tasks are already running, which is the limit. Wait for one to \
         report, cancel one with `task_cancel`, or run this call without `background`."
    ))
}

/// What a background run's output is recorded as, written with its row.
pub(super) struct RecordedOutcome {
    /// The text its report carries.
    pub(super) report: String,
    /// The entry a spill writes, which the row names.
    pub(super) spilled: Option<String>,
    /// Every scratchpad entry the outcome writes: its images', a spill's, and the one the call
    /// named.
    pub(super) entries: Vec<meka_store::background::SavedOutput>,
}

/// What a background run's `output` is recorded as: the text its report carries, the entry a spill
/// writes, and the entry the call named with what goes in it, through the doors a round's result
/// takes. Its images go to scratchpad entries first, since a report carries text alone. Then the
/// entry the call named takes the output, as a round's result's does, and otherwise a text over
/// the report's bound spills whole, the report keeping its head, under the name the tool hinted.
/// The bound is the report's own, below any a tool sizes its result to, so it cuts a result the
/// tool sized to the context too; the note on a refused entry follows the head, not the tail.
/// Nothing is written here: every entry goes with the row, through
/// [`record_background_outcome`].
pub(super) async fn background_outcome(
    store: &meka_store::Store,
    session_id: Uuid,
    task_id: &str,
    tool_name: &str,
    mut output: meka_tools::ToolOutput,
    requested_entry: Option<&str>,
    inherited_names: &[String],
) -> RecordedOutcome {
    use meka_tools::scratchpad::{
        Redirect, free_scratchpad_name, image_entries, notes_of, redirect,
    };
    let saved = |name: String, content: String| meka_store::background::SavedOutput {
        session_id,
        name,
        content,
    };
    let wanted = output
        .spill_hint
        .name
        .clone()
        .unwrap_or_else(|| meka_tools::background::spill_entry_name(task_id, tool_name));
    let mut entries = match image_entries(store, session_id, &mut output.content, &wanted).await {
        Ok(images) => images
            .into_iter()
            .map(|(name, content)| saved(name, content))
            .collect(),
        Err(error) => {
            tracing::warn!(
                "background task {task_id}: failed to save an image to the scratchpad: {error}"
            );
            Vec::new()
        }
    };
    let mut note = String::new();
    if let Some(name) = requested_entry.filter(|_| output.is_output) {
        match redirect(inherited_names, name, &output.content) {
            Some(Redirect::Save {
                name,
                text,
                reference,
            }) => {
                entries.push(saved(name, text));
                let notes = meka_base::conversation::ContentBlock::tool_result_text_content(
                    &notes_of(&output.content),
                );
                let report = if notes.is_empty() {
                    reference
                } else {
                    format!("{reference}\n\n{notes}")
                };
                return RecordedOutcome {
                    report,
                    spilled: None,
                    entries,
                };
            }
            Some(Redirect::Refused(refusal)) => note = refusal,
            None => {}
        }
    }
    let text = meka_base::conversation::ContentBlock::tool_result_text_content(&output.content);
    let (inline, whole) = meka_tools::background::split_outcome(&text);
    let spilled = match whole {
        None => None,
        Some(full) => match free_scratchpad_name(store, session_id, wanted).await {
            Ok(name) => {
                entries.push(saved(name.clone(), full));
                Some(name)
            }
            // Not fatal: the head still reaches the model, and losing the tail is far better
            // than losing the whole report.
            Err(error) => {
                tracing::warn!(
                    "background task {task_id}: failed to spill output to the scratchpad: {error}"
                );
                None
            }
        },
    };
    RecordedOutcome {
        report: inline + &note,
        spilled,
        entries,
    }
}

/// How long a failed outcome write waits before its one retry: enough for the `SQLITE_BUSY` a
/// sibling process's write produces to clear, short enough not to hold the task's slot noticeably.
const OUTCOME_RETRY_DELAY: std::time::Duration = std::time::Duration::from_millis(250);

/// Record a finished task's outcome so its row is never left `running` with no task behind it.
///
/// A failed write is retried once, and a second failure marks the row `failed` with the error as
/// its outcome. Warning and moving on would leave the row `running`, which the next session open
/// sweeps to `interrupted`: the model would then be told the work died, when it finished and
/// merely went unrecorded.
pub(super) async fn record_background_outcome(
    store: &meka_store::Store,
    task_id: &str,
    status: meka_base::task::TaskStatus,
    outcome: RecordedOutcome,
) {
    let background = store.background_store();
    // The entries go in the write that is guarded on the row still running, so an outcome a stop
    // recorded first leaves none behind.
    let finish = || {
        let background = background.clone();
        let RecordedOutcome {
            report,
            spilled,
            entries,
        } = &outcome;
        async move {
            if entries.is_empty() {
                background
                    .finish_background_task(task_id, status, Some(report.clone()), spilled.clone())
                    .await
            } else {
                background
                    .finish_background_task_with_entries(
                        task_id,
                        status,
                        report.clone(),
                        spilled.clone(),
                        entries.clone(),
                    )
                    .await
            }
        }
    };
    let Err(error) = finish().await else {
        return;
    };
    tracing::warn!("background task {task_id} finished but failed to record it; retrying: {error}");
    tokio::time::sleep(OUTCOME_RETRY_DELAY).await;
    let Err(error) = finish().await else {
        return;
    };
    tracing::warn!(
        "background task {task_id} finished but failed to record it; marking it failed: {error}"
    );
    let failure = format!("The tool finished, but its result could not be recorded: {error}");
    if let Err(error) = background
        .finish_background_task(
            task_id,
            meka_base::task::TaskStatus::Failed,
            Some(failure),
            None,
        )
        .await
    {
        tracing::error!(
            "failed to mark background task {task_id} failed; it stays listed as running until the next \
             session opens: {error}"
        );
    }
}

#[cfg(test)]
mod tests;
