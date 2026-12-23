use super::*;
use crate::{
    testing::{agent_with_registry_for_test, register_checklist_tools},
    tests::{SendFileFixture, send_file_registry, send_file_registry_without_a_loader},
};

/// A result with nothing in it, as an MCP server's empty `content` arrives, is said as one,
/// with the failure flag it came with; a result with words in it is left alone.
#[test]
fn an_empty_result_says_it_returned_nothing() {
    let said = said_even_when_empty(
        "mcp__drive__sync",
        meka_tools::ToolOutput::text(String::new(), true),
    );
    assert!(said.is_error);
    assert!(matches!(
        said.content.as_slice(),
        [meka_base::conversation::ToolResultContent::Text { text }]
            if text == "mcp__drive__sync returned no output."
    ));
    let kept = said_even_when_empty(
        "file_read",
        meka_tools::ToolOutput::text("words".to_string(), false),
    );
    assert!(matches!(
        kept.content.as_slice(),
        [meka_base::conversation::ToolResultContent::Text { text }] if text == "words"
    ));
}

/// The prompt claims to show every argument the call was made with. `background` is taken out
/// of the arguments before dispatch, so without this it would be the one argument a user could
/// not see, and it is the one that decides whether the call keeps running after the turn ends.
#[test]
fn a_detaching_call_says_so_at_the_prompt() {
    let input = serde_json::json!({"command": "sleep 600"});
    assert_eq!(
        super::approval_input(&input, true),
        serde_json::json!({"command": "sleep 600", "background": true})
    );
    assert_eq!(super::approval_input(&input, false), input);
}

/// A non-object input has nowhere to put the flag, and inventing a shape for it would be worse
/// than leaving it alone.
#[test]
fn a_non_object_input_is_left_alone() {
    let input = serde_json::json!("bare");
    assert_eq!(super::approval_input(&input, true), input);
}

/// The tool's output is marked as such and a word about the call is not: a result the tool
/// returned, and a failure it reports when its failures are its output, as a command's exit
/// is; neither a failure from a tool whose failed result is a complaint nor Meka's own
/// refusal. The `scratchpad` redirect takes the former and leaves the latter inline, so a
/// caller that redirected a refused call still reads why.
#[tokio::test]
async fn the_tools_output_is_told_apart_from_a_word_about_the_call() {
    use meka_provider::mock::MockProvider;

    struct Fixture(&'static str);

    #[async_trait::async_trait]
    impl meka_tools::Tool for Fixture {
        fn definition(&self) -> ToolDefinition {
            ToolDefinition {
                name: self.0.to_string(),
                description: "fixture".to_string(),
                parameters: serde_json::json!({"type": "object", "properties": {}}),
                ..Default::default()
            }
        }

        fn required_permission(&self) -> meka_base::permission::Permission {
            meka_base::permission::Permission::Read
        }

        fn reports_failure_as_output(&self) -> bool {
            self.0 == "command"
        }

        async fn execute(
            &self,
            _input: serde_json::Value,
            _context: meka_tools::ToolContext,
        ) -> meka_base::error::Result<meka_tools::ToolOutput> {
            match self.0 {
                "command" | "complaining" => {
                    Ok(meka_tools::ToolOutput::text("failed".to_string(), true))
                }
                "succeeding" => Ok(meka_tools::ToolOutput::text("done".to_string(), false)),
                _ => Err(meka_base::error::MekaError::ToolExecution {
                    tool_name: self.0.to_string(),
                    message: "refused".to_string(),
                }),
            }
        }
    }

    let names = ["command", "complaining", "succeeding", "refusing"];
    let registry = meka_tools::ToolRegistry::for_test(
        names
            .into_iter()
            .map(|name| Arc::new(Fixture(name)) as Arc<dyn meka_tools::Tool>)
            .collect(),
    );
    let (agent, _store) =
        agent_with_registry_for_test(Arc::new(MockProvider::from_rounds(vec![])), registry).await;
    let message = meka_base::conversation::Message {
        role: meka_base::conversation::Role::Assistant,
        content: names
            .iter()
            .enumerate()
            .map(
                |(index, name)| meka_base::conversation::ContentBlock::ToolUse {
                    id: format!("call-{}", index + 1),
                    name: name.to_string(),
                    input: serde_json::json!({ "scratchpad": "probe" }),
                    unparsed: None,
                    provider_fields: None,
                },
            )
            .collect(),
        provider_fields: None,
    };
    let (results, _, inline_results, _) = agent
        .execute_tool_calls(
            &message,
            &[],
            &meka_provider::Attribution::default(),
            CancellationToken::new(),
        )
        .await;
    assert_eq!(results.len(), 4);
    assert_eq!(
        inline_results,
        vec!["call-2".to_string(), "call-4".to_string()],
        "a complaint and a refusal stay inline; a command's failure and a result are output"
    );
}

/// A tool that panics is a failed result, not a dead turn: the assistant's `tool_use` is
/// already in memory when the tools run, and a panic that unwinds the turn leaves the
/// conversation ending on a call with no result, rejected by the provider on every later
/// request until the session is evicted.
#[tokio::test]
async fn a_tool_that_panics_is_a_failed_result() {
    use meka_provider::mock::MockProvider;

    struct Panicking;

    #[async_trait::async_trait]
    impl meka_tools::Tool for Panicking {
        fn definition(&self) -> ToolDefinition {
            ToolDefinition {
                name: "panicking".to_string(),
                description: "fixture".to_string(),
                parameters: serde_json::json!({"type": "object", "properties": {}}),
                ..Default::default()
            }
        }

        fn required_permission(&self) -> meka_base::permission::Permission {
            meka_base::permission::Permission::Read
        }

        async fn execute(
            &self,
            _input: serde_json::Value,
            _context: meka_tools::ToolContext,
        ) -> meka_base::error::Result<meka_tools::ToolOutput> {
            panic!("the fixture panics")
        }
    }

    let registry = meka_tools::ToolRegistry::for_test(vec![Arc::new(Panicking)]);
    let (agent, _store) =
        agent_with_registry_for_test(Arc::new(MockProvider::from_rounds(vec![])), registry).await;
    let call = meka_base::conversation::Message {
        role: meka_base::conversation::Role::Assistant,
        content: vec![meka_base::conversation::ContentBlock::ToolUse {
            id: "call-1".to_string(),
            name: "panicking".to_string(),
            input: serde_json::json!({}),
            unparsed: None,
            provider_fields: None,
        }],
        provider_fields: None,
    };
    let (results, ..) = agent
        .execute_tool_calls(
            &call,
            &[],
            &meka_provider::Attribution::default(),
            CancellationToken::new(),
        )
        .await;
    let meka_base::conversation::ContentBlock::ToolResult {
        content, is_error, ..
    } = &results[0]
    else {
        panic!("a result for the call: {results:?}");
    };
    assert!(is_error);
    let text = meka_base::conversation::ContentBlock::tool_result_text_content(content);
    assert!(text.contains("panicked"), "{text}");
}

/// A call the dispatcher cannot run reads under the label a tool's returned error reads under,
/// each with its message after it: the dispatcher's words about a call are Meka's verdict on it as
/// much as a tool's, and on a wire with no error flag on a tool result the label is the only mark.
#[tokio::test]
async fn an_unknown_tool_reads_under_the_label_a_tool_s_error_reads_under() {
    use meka_provider::mock::MockProvider;

    struct Failing;

    #[async_trait::async_trait]
    impl meka_tools::Tool for Failing {
        fn definition(&self) -> ToolDefinition {
            ToolDefinition {
                name: "failing".to_string(),
                description: "fixture".to_string(),
                parameters: serde_json::json!({"type": "object", "properties": {}}),
                ..Default::default()
            }
        }

        fn required_permission(&self) -> meka_base::permission::Permission {
            meka_base::permission::Permission::Read
        }

        async fn execute(
            &self,
            _input: serde_json::Value,
            _context: meka_tools::ToolContext,
        ) -> meka_base::error::Result<meka_tools::ToolOutput> {
            Err(meka_base::error::MekaError::ToolExecution {
                tool_name: "failing".to_string(),
                message: "the fixture failed".to_string(),
            })
        }
    }

    let registry = meka_tools::ToolRegistry::for_test(vec![Arc::new(Failing)]);
    let (agent, _store) =
        agent_with_registry_for_test(Arc::new(MockProvider::from_rounds(vec![])), registry).await;
    let call = |id: &str, name: &str| meka_base::conversation::ContentBlock::ToolUse {
        id: id.to_string(),
        name: name.to_string(),
        input: serde_json::json!({}),
        unparsed: None,
        provider_fields: None,
    };
    let calls = meka_base::conversation::Message {
        role: meka_base::conversation::Role::Assistant,
        content: vec![
            call("call-1", "failing"),
            call("call-2", "quarterly_report"),
        ],
        provider_fields: None,
    };
    let (results, ..) = agent
        .execute_tool_calls(
            &calls,
            &[],
            &meka_provider::Attribution::default(),
            CancellationToken::new(),
        )
        .await;
    let read: Vec<(String, bool)> = results
        .iter()
        .map(|result| match result {
            meka_base::conversation::ContentBlock::ToolResult {
                content, is_error, ..
            } => (
                meka_base::conversation::ContentBlock::tool_result_text_content(content),
                *is_error,
            ),
            other => panic!("a result for each call: {other:?}"),
        })
        .collect();
    assert_eq!(read, vec![
        ("Tool error: the fixture failed".to_string(), true),
        (
            "Tool error: unknown tool 'quarterly_report'.".to_string(),
            true
        ),
    ]);
}

/// A tool that runs outside any confinement Meka can apply is refused at `workspace`, for
/// every requirement above it, not only for `Unrestricted`.
///
/// Deleting the gate fails open, because `resolve_tool_permission`'s fallback for an
/// unannotated MCP tool is `Unrestricted` and `Workspace.allows(Unrestricted)` is `true` by
/// design. It is keyed on `is_within` rather than on a literal pair of rungs, so a comparison
/// naming one rung cannot stand in for the order.
///
/// The two controls matter as much as the refusals. A confinable tool with the same requirement
/// must still dispatch, or the gate is just a permission check; and a requirement the level
/// does cover must dispatch even when the tool is unconfinable.
#[tokio::test]
async fn an_unconfinable_tool_is_refused_at_workspace_for_every_requirement_above_it() {
    use meka_provider::mock::MockProvider;

    struct Fixture {
        name: &'static str,
        required: meka_base::permission::Permission,
        unconfinable: bool,
    }

    #[async_trait::async_trait]
    impl meka_tools::Tool for Fixture {
        fn definition(&self) -> ToolDefinition {
            ToolDefinition {
                name: self.name.to_string(),
                description: "fixture".to_string(),
                parameters: serde_json::json!({"type": "object", "properties": {}}),
                ..Default::default()
            }
        }

        fn required_permission(&self) -> meka_base::permission::Permission {
            self.required
        }

        fn runs_outside_confinement(&self) -> bool {
            self.unconfinable
        }

        async fn execute(
            &self,
            _input: serde_json::Value,
            _context: meka_tools::ToolContext,
        ) -> meka_base::error::Result<meka_tools::ToolOutput> {
            Ok(meka_tools::ToolOutput::text(
                "dispatched".to_string(),
                false,
            ))
        }
    }

    let registry = meka_tools::ToolRegistry::for_test(Vec::new());
    for (name, required, unconfinable) in [
        (
            "mcp__x__unrestricted",
            meka_base::permission::Permission::Unrestricted,
            true,
        ),
        (
            "mcp__x__read",
            meka_base::permission::Permission::Read,
            true,
        ),
        (
            "builtin_unrestricted",
            meka_base::permission::Permission::Unrestricted,
            false,
        ),
    ] {
        registry
            .register_for_test(Arc::new(Fixture {
                name,
                required,
                unconfinable,
            }))
            .expect("registration");
    }

    let (agent, _store) =
        agent_with_registry_for_test(Arc::new(MockProvider::from_rounds(vec![])), registry).await;
    agent
        .cells
        .permission
        .set_unchecked(meka_base::permission::Permission::Workspace);

    for (name, refused) in [
        ("mcp__x__unrestricted", true),
        // Within the level, so the gate has no business firing.
        ("mcp__x__read", false),
        // Above the level but confinable: it has its own door downstream.
        ("builtin_unrestricted", false),
    ] {
        let output = agent
            .resolve_and_execute_tool(
                ResolvedCall {
                    tool_call_id: "call-1",
                    name,
                    input: &serde_json::json!({}),
                    unparsed: None,
                },
                &[],
                &meka_provider::Attribution::default(),
                CancellationToken::new(),
            )
            .await;
        let body = output.text_content();
        if refused {
            assert!(
                output.is_error,
                "{name} must be refused at workspace: {body}"
            );
            assert!(
                body.contains("does not sandbox"),
                "{name}'s refusal must say why: {body}"
            );
        } else {
            assert!(
                !body.contains("does not sandbox"),
                "{name} must not be refused by the confinement gate: {body}"
            );
        }
    }
}

/// A call whose arguments were not an object is refused with the reason, at the one door every
/// call passes, and the tool never runs on arguments the model did not give.
#[tokio::test]
async fn a_call_whose_arguments_were_not_an_object_is_refused_before_the_tool_runs() {
    use meka_provider::mock::MockProvider;

    struct Fixture(Arc<std::sync::atomic::AtomicBool>);

    #[async_trait::async_trait]
    impl meka_tools::Tool for Fixture {
        fn definition(&self) -> ToolDefinition {
            ToolDefinition {
                name: "read_thing".to_string(),
                description: "fixture".to_string(),
                parameters: serde_json::json!({"type": "object", "properties": {}}),
                ..Default::default()
            }
        }

        fn required_permission(&self) -> meka_base::permission::Permission {
            meka_base::permission::Permission::Read
        }

        async fn execute(
            &self,
            _input: serde_json::Value,
            _context: meka_tools::ToolContext,
        ) -> meka_base::error::Result<meka_tools::ToolOutput> {
            self.0.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(meka_tools::ToolOutput::text("ran".to_string(), false))
        }
    }

    let ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let registry = meka_tools::ToolRegistry::for_test(vec![Arc::new(Fixture(Arc::clone(&ran)))]);
    let (agent, _store) =
        agent_with_registry_for_test(Arc::new(MockProvider::from_rounds(vec![])), registry).await;
    let unparsed = meka_base::conversation::UnparsedArguments {
        text: Some("{\"path\": ".to_string()),
        error: "invalid JSON arguments: EOF while parsing".to_string(),
    };
    let output = agent
        .resolve_and_execute_tool(
            ResolvedCall {
                tool_call_id: "call-1",
                name: "read_thing",
                input: &serde_json::json!({}),
                unparsed: Some(&unparsed),
            },
            &[],
            &meka_provider::Attribution::default(),
            CancellationToken::new(),
        )
        .await;
    assert!(output.is_error);
    assert_eq!(
        output.text_content(),
        "Tool error: invalid JSON arguments: EOF while parsing"
    );
    assert!(
        !ran.load(std::sync::atomic::Ordering::SeqCst),
        "the tool never ran"
    );
}

/// A detached call the background machinery would refuse is refused before anyone is asked
/// to approve it: with the switch on and the ceiling at zero, the prompt would put a question
/// to the user whose answer could not matter.
#[tokio::test]
async fn a_detached_call_that_cannot_start_is_refused_before_approval_is_asked() {
    use meka_provider::mock::MockProvider;

    struct Fixture;

    #[async_trait::async_trait]
    impl meka_tools::Tool for Fixture {
        fn definition(&self) -> ToolDefinition {
            ToolDefinition {
                name: "write_thing".to_string(),
                description: "fixture".to_string(),
                parameters: serde_json::json!({"type": "object", "properties": {}}),
                ..Default::default()
            }
        }

        fn required_permission(&self) -> meka_base::permission::Permission {
            meka_base::permission::Permission::Workspace
        }

        async fn execute(
            &self,
            _input: serde_json::Value,
            _context: meka_tools::ToolContext,
        ) -> meka_base::error::Result<meka_tools::ToolOutput> {
            Ok(meka_tools::ToolOutput::text("ran".to_string(), false))
        }
    }

    let registry = meka_tools::ToolRegistry::for_test(vec![Arc::new(
        meka_tools::DetachableForTest(Arc::new(Fixture)),
    )]);
    // Deliberately no `enable_background`: the ceiling is zero, as on a default installation.
    let (mut agent, _store) =
        agent_with_registry_for_test(Arc::new(MockProvider::from_rounds(vec![])), registry).await;
    let recorder = Arc::new(meka_base::ports::testing::Recorder::new());
    agent.cells.record_for_test(&recorder);
    // Above the level (`read`) with the switch on, so the call would be asked about.
    agent.cells.permission.set_approvals(true);
    agent.cells.session_id.set(Uuid::new_v4());

    let output = agent
        .resolve_and_execute_tool(
            ResolvedCall {
                tool_call_id: "call-1",
                name: "write_thing",
                input: &serde_json::json!({"background": true}),
                unparsed: None,
            },
            &[],
            &meka_provider::Attribution::default(),
            CancellationToken::new(),
        )
        .await;
    let body = output.text_content();
    assert!(output.is_error, "{body}");
    assert!(body.contains("background calls are disabled"), "{body}");
    assert!(
        recorder.permission_requests().is_empty(),
        "nobody is asked to approve a call that is refused anyway: {:?}",
        recorder.permission_requests()
    );
}

/// A failed call changed nothing, whatever it reports: the change a tool attached to a failure is
/// dropped at the result door, so no host draws it; a success keeps its own, and a failed command
/// keeps how it ended, which is a fact about the failure.
#[tokio::test]
async fn a_failed_call_carries_no_change() {
    struct Fixture {
        fails: bool,
    }

    #[async_trait::async_trait]
    impl meka_tools::Tool for Fixture {
        fn definition(&self) -> ToolDefinition {
            ToolDefinition {
                name: "change_thing".to_string(),
                description: "fixture".to_string(),
                parameters: serde_json::json!({"type": "object", "properties": {}}),
                ..Default::default()
            }
        }

        fn required_permission(&self) -> meka_base::permission::Permission {
            meka_base::permission::Permission::Read
        }

        async fn execute(
            &self,
            _input: serde_json::Value,
            _context: meka_tools::ToolContext,
        ) -> meka_base::error::Result<meka_tools::ToolOutput> {
            Ok(meka_tools::ToolOutput {
                metadata: Some(meka_base::ports::ToolOutputMetadata::Diff {
                    path: None,
                    old_text: Some("before".to_string()),
                    new_text: Some("after".to_string()),
                }),
                ..meka_tools::ToolOutput::text("ran".to_string(), self.fails)
            })
        }
    }

    let context = || meka_tools::ToolContext::for_test(CancellationToken::new());
    let failed = Agent::run_tool(&Fixture { fails: true }, &serde_json::json!({}), context()).await;
    assert!(failed.is_error);
    assert!(failed.metadata.is_none(), "{:?}", failed.metadata);
    let succeeded =
        Agent::run_tool(&Fixture { fails: false }, &serde_json::json!({}), context()).await;
    assert!(succeeded.metadata.is_some());

    struct Exited;

    #[async_trait::async_trait]
    impl meka_tools::Tool for Exited {
        fn definition(&self) -> ToolDefinition {
            ToolDefinition {
                name: "exit_thing".to_string(),
                description: "fixture".to_string(),
                parameters: serde_json::json!({"type": "object", "properties": {}}),
                ..Default::default()
            }
        }

        fn required_permission(&self) -> meka_base::permission::Permission {
            meka_base::permission::Permission::Read
        }

        async fn execute(
            &self,
            _input: serde_json::Value,
            _context: meka_tools::ToolContext,
        ) -> meka_base::error::Result<meka_tools::ToolOutput> {
            Ok(meka_tools::ToolOutput {
                metadata: Some(meka_base::ports::ToolOutputMetadata::CommandExit {
                    exit_code: Some(7),
                    signal: None,
                    reason: None,
                    closing: None,
                }),
                ..meka_tools::ToolOutput::text("exit 7".to_string(), true)
            })
        }
    }

    let exited = Agent::run_tool(&Exited, &serde_json::json!({}), context()).await;
    assert!(
        matches!(
            exited.metadata,
            Some(meka_base::ports::ToolOutputMetadata::CommandExit {
                exit_code: Some(7),
                ..
            })
        ),
        "{:?}",
        exited.metadata
    );
}

/// With `[shell].sandbox = false`, `shell_execute` at `read` is refused however the user
/// answers: an approved call runs at the level, and nothing can confine it there. Asking first
/// would put a question to the user whose yes could not matter, the way `admit_detach`
/// refuses a detached call ahead of the prompt. The refusal reaches the model unasked, in the
/// words `execute` would have used.
#[tokio::test]
async fn a_call_the_level_alone_refuses_is_not_asked_about() {
    use meka_provider::mock::MockProvider;

    let registry =
        meka_tools::ToolRegistry::for_test(vec![meka_tools::shell::unsandboxed_for_test(
            meka_tools::session::ToolSite::for_test()
                .with_permission(meka_base::permission::SharedPermission::new(
                    meka_base::permission::Permission::Read,
                    meka_base::permission::EnabledPermissions::ALL,
                ))
                .with_cwd(meka_base::workspace::cwd_for_test()),
        )]);
    let (mut agent, _store) =
        agent_with_registry_for_test(Arc::new(MockProvider::from_rounds(vec![])), registry).await;
    let recorder = Arc::new(meka_base::ports::testing::Recorder::new());
    agent.cells.record_for_test(&recorder);
    // `read` with the switch on: the tool requires `unrestricted`, so this call is asked about
    // unless something ahead of the prompt has the answer.
    agent.cells.permission.set_approvals(true);

    let output = agent
        .resolve_and_execute_tool(
            ResolvedCall {
                tool_call_id: "call-1",
                name: "shell_execute",
                input: &serde_json::json!({"command": "true"}),
                unparsed: None,
            },
            &[],
            &meka_provider::Attribution::default(),
            CancellationToken::new(),
        )
        .await;
    let body = output.text_content();
    assert!(output.is_error, "{body}");
    assert!(body.contains("`[shell].sandbox = false`"), "{body}");
    assert!(
        recorder.permission_requests().is_empty(),
        "nobody is asked to approve a call the level refuses anyway: {:?}",
        recorder.permission_requests()
    );
}

/// A call that never executed must not spend the tool's one advisory. Otherwise a permission
/// denial swallows the hint, and the retry after the user grants permission is exactly the
/// silent call this machinery exists to prevent.
#[tokio::test]
async fn a_call_that_did_not_run_keeps_its_advisory_slot() {
    use meka_provider::mock::MockProvider;

    let (agent, _store) = agent_with_registry_for_test(
        Arc::new(MockProvider::from_rounds(vec![])),
        send_file_registry(),
    )
    .await;
    let name = "mcp__bridge__send_file";
    let schema = meka_tools::Tool::definition(&SendFileFixture).parameters;
    let input = serde_json::json!({"path": "/tmp/a.png", "caption": "one"});

    let denied = agent.schema_advisory(name, &input, &schema, false);
    assert!(denied.is_some(), "a denied call is still told");

    let retried = agent.schema_advisory(name, &input, &schema, true);
    assert!(retried.is_some(), "the denial must not have spent the slot");

    let third = agent.schema_advisory(name, &input, &schema, true);
    assert!(third.is_none(), "but a call that ran spends it");
}

/// Only a call that ran and succeeded spends the tool's one advisory. A call that ran and
/// failed is about to be retried, and a retry on an argument the tool never read is the call
/// the advisory exists to prevent.
#[tokio::test]
async fn a_failed_call_keeps_the_advisory_slot_and_a_successful_one_spends_it() {
    use meka_provider::mock::MockProvider;

    async fn send(agent: &Agent, path: &str) -> meka_tools::ToolOutput {
        agent
            .resolve_and_execute_tool(
                ResolvedCall {
                    tool_call_id: "call-1",
                    name: "mcp__bridge__send_file",
                    input: &serde_json::json!({"path": path, "caption": "one"}),
                    unparsed: None,
                },
                &["mcp__bridge__send_file".to_string()],
                &meka_provider::Attribution::default(),
                CancellationToken::new(),
            )
            .await
    }
    const ADVISORY: &str = "Sent but not declared in this tool's schema";

    let (agent, _store) = agent_with_registry_for_test(
        Arc::new(MockProvider::from_rounds(vec![])),
        send_file_registry(),
    )
    .await;

    let failed = send(&agent, "/missing.png").await;
    assert!(failed.is_error, "{}", failed.text_content());
    assert!(
        failed.text_content().contains(ADVISORY),
        "{}",
        failed.text_content()
    );
    let failed_again = send(&agent, "/missing.png").await;
    assert!(
        failed_again.text_content().contains(ADVISORY),
        "a failed call must not have spent the slot: {}",
        failed_again.text_content()
    );

    let succeeded = send(&agent, "/tmp/a.png").await;
    assert!(!succeeded.is_error, "{}", succeeded.text_content());
    assert!(
        succeeded.text_content().contains(ADVISORY),
        "the first call that succeeds is still told: {}",
        succeeded.text_content()
    );
    let again = send(&agent, "/tmp/a.png").await;
    assert!(
        !again.text_content().contains(ADVISORY),
        "and it spends the slot: {}",
        again.text_content()
    );
}

/// The request after a round reports how long each of the round's calls took, in dispatch
/// order, which is only knowable here.
#[tokio::test]
async fn a_round_reports_the_duration_of_each_call_in_dispatch_order() {
    use meka_provider::mock::MockProvider;

    let (agent, store) = agent_with_registry_for_test(
        Arc::new(MockProvider::from_rounds(vec![])),
        meka_tools::ToolRegistry::for_test(Vec::new()),
    )
    .await;
    register_checklist_tools(&agent, &store);
    let message = Message {
        role: meka_base::conversation::Role::Assistant,
        content: vec![
            ContentBlock::ToolUse {
                id: "call-1".to_string(),
                name: "checklist_add".to_string(),
                input: serde_json::json!({"items": ["first"]}),
                unparsed: None,
                provider_fields: None,
            },
            ContentBlock::ToolUse {
                id: "call-2".to_string(),
                name: "no_such_tool".to_string(),
                input: serde_json::json!({}),
                unparsed: None,
                provider_fields: None,
            },
        ],
        provider_fields: None,
    };
    let (results, durations, ..) = agent
        .execute_tool_calls(
            &message,
            &[],
            &meka_provider::Attribution::default(),
            CancellationToken::new(),
        )
        .await;
    assert_eq!(results.len(), 2);
    let names: Vec<&str> = durations
        .iter()
        .map(|duration| duration.name.as_str())
        .collect();
    assert_eq!(names, vec!["checklist_add", "no_such_tool"]);
}

/// The calls of one assistant message run concurrently, and an edit that names a task awaits
/// the store while one that does not finishes at once; the replay applies them in source
/// order, so the live list has to be built in source order too.
#[tokio::test]
async fn two_edits_in_one_message_land_in_the_order_the_model_wrote_them() {
    use meka_base::task::TaskStatus;
    use meka_provider::mock::MockProvider;

    let (agent, store) = agent_with_registry_for_test(
        Arc::new(MockProvider::from_rounds(vec![])),
        meka_tools::ToolRegistry::for_test(Vec::new()),
    )
    .await;
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("a session");
    agent.cells.session_id.set(session_id);
    store
        .background_store()
        .start_background_task(&meka_base::task::BackgroundTask {
            id: "1a2b3c4d-0000-4000-8000-000000000000".to_string(),
            session_id,
            tool: "shell_execute".to_string(),
            label: "make".to_string(),
            status: TaskStatus::Running,
            outcome: None,
            scratchpad_entry: None,
            started_at: chrono::Utc::now(),
            finished_at: None,
            announced_at: None,
            delivered_at: None,
            subagent_id: None,
        })
        .await
        .expect("a task");
    register_checklist_tools(&agent, &store);
    agent.cells.checklist.update(|state| {
        state.add(vec![meka_base::checklist::NewItem {
            text: "build".to_string(),
            status: meka_base::checklist::ChecklistStatus::Pending,
        }]);
    });

    let message = Message {
        role: Role::Assistant,
        content: vec![
            ContentBlock::ToolUse {
                id: "edit-1".to_string(),
                name: "checklist_edit".to_string(),
                input: serde_json::json!({
                    "id": 1, "status": "deferred", "reason": "building", "task": "1a2b3c4d"
                }),
                unparsed: None,
                provider_fields: None,
            },
            ContentBlock::ToolUse {
                id: "edit-2".to_string(),
                name: "checklist_edit".to_string(),
                input: serde_json::json!({"id": 1, "status": "in_progress"}),
                unparsed: None,
                provider_fields: None,
            },
        ],
        provider_fields: None,
    };
    let (results, ..) = agent
        .execute_tool_calls(
            &message,
            &[],
            &meka_provider::Attribution::default(),
            CancellationToken::new(),
        )
        .await;
    assert!(
        results
            .iter()
            .all(|block| matches!(block, ContentBlock::ToolResult {
                is_error: false,
                ..
            })),
        "both edits apply: {results:?}"
    );
    let item = &agent.cells.checklist.get().items[0];
    assert_eq!(
        item.status,
        meka_base::checklist::ChecklistStatus::InProgress,
        "the second edit in the message is the last word, as the replay will read it"
    );
    assert_eq!(item.task, None);
}

/// Every result records with it what a screen draws of the call: the code a command exited
/// with, the change a call made, and the list a checklist call's batch left, so a resumed
/// session draws the call as the live run did.
#[tokio::test]
async fn a_result_records_what_a_screen_draws_of_it() {
    use meka_base::conversation::ResultDisplay;
    use meka_provider::mock::MockProvider;

    struct Reporting {
        name: &'static str,
        fails: bool,
        metadata: meka_base::ports::ToolOutputMetadata,
    }

    #[async_trait::async_trait]
    impl meka_tools::Tool for Reporting {
        fn definition(&self) -> ToolDefinition {
            ToolDefinition {
                name: self.name.to_string(),
                description: "fixture".to_string(),
                parameters: serde_json::json!({"type": "object", "properties": {}}),
                ..Default::default()
            }
        }

        fn required_permission(&self) -> meka_base::permission::Permission {
            meka_base::permission::Permission::Read
        }

        async fn execute(
            &self,
            _input: serde_json::Value,
            _context: meka_tools::ToolContext,
        ) -> meka_base::error::Result<meka_tools::ToolOutput> {
            Ok(meka_tools::ToolOutput {
                metadata: Some(self.metadata.clone()),
                ..meka_tools::ToolOutput::text("out".to_string(), self.fails)
            })
        }
    }

    let (agent, store) = agent_with_registry_for_test(
        Arc::new(MockProvider::from_rounds(vec![])),
        meka_tools::ToolRegistry::for_test(Vec::new()),
    )
    .await;
    agent
        .tool_registry
        .register_for_test(Arc::new(Reporting {
            name: "exits",
            fails: true,
            metadata: meka_base::ports::ToolOutputMetadata::CommandExit {
                exit_code: Some(3),
                signal: None,
                reason: None,
                closing: None,
            },
        }))
        .expect("registration");
    agent
        .tool_registry
        .register_for_test(Arc::new(Reporting {
            name: "changes",
            fails: false,
            metadata: meka_base::ports::ToolOutputMetadata::Diff {
                path: None,
                old_text: Some("a\n".to_string()),
                new_text: Some("b\n".to_string()),
            },
        }))
        .expect("registration");
    register_checklist_tools(&agent, &store);
    let calls = Message {
        role: Role::Assistant,
        content: vec![
            ContentBlock::ToolUse {
                id: "exits-1".to_string(),
                name: "exits".to_string(),
                input: serde_json::json!({}),
                unparsed: None,
                provider_fields: None,
            },
            ContentBlock::ToolUse {
                id: "changes-1".to_string(),
                name: "changes".to_string(),
                input: serde_json::json!({}),
                unparsed: None,
                provider_fields: None,
            },
            ContentBlock::ToolUse {
                id: "add-1".to_string(),
                name: "checklist_add".to_string(),
                input: serde_json::json!({"items": ["first"]}),
                unparsed: None,
                provider_fields: None,
            },
        ],
        provider_fields: None,
    };
    let (results, ..) = agent
        .execute_tool_calls(
            &calls,
            &[],
            &meka_provider::Attribution::default(),
            CancellationToken::new(),
        )
        .await;
    let displays: Vec<Option<ResultDisplay>> = results
        .into_iter()
        .map(|block| match block {
            ContentBlock::ToolResult { display, .. } => display,
            other => panic!("a result: {other:?}"),
        })
        .collect();
    assert_eq!(
        displays[0],
        Some(ResultDisplay {
            exit_code: Some(3),
            ..Default::default()
        })
    );
    assert_eq!(
        displays[1],
        Some(ResultDisplay {
            change: Some(meka_base::conversation::Change::between(
                Some("a\n"),
                Some("b\n")
            )),
            ..Default::default()
        })
    );
    assert_eq!(
        displays[2]
            .as_ref()
            .and_then(|display| display.checklist.as_ref())
            .map(|items| items
                .iter()
                .map(|item| item.text.as_str())
                .collect::<Vec<_>>()),
        Some(vec!["first"])
    );
}

/// Run `message`'s calls and announce their ends, as a round does, with the results unsettled.
async fn run_and_announce(agent: &Agent, message: &Message) {
    let (results, _, _, pending) = agent
        .execute_tool_calls(
            message,
            &[],
            &meka_provider::Attribution::default(),
            CancellationToken::new(),
        )
        .await;
    agent.announce_completions(&results, pending).await;
}

/// One `ChecklistUpdated` per change. A read changes nothing and announces nothing; an edit
/// that empties the list announces the empty list, which is what lets a surface clear it.
#[tokio::test]
async fn an_unchanged_checklist_is_not_re_announced_and_an_emptied_one_is() {
    use meka_provider::mock::MockProvider;

    let (mut agent, store) = agent_with_registry_for_test(
        Arc::new(MockProvider::from_rounds(vec![])),
        meka_tools::ToolRegistry::for_test(Vec::new()),
    )
    .await;
    register_checklist_tools(&agent, &store);
    let recorder = Arc::new(meka_base::ports::testing::Recorder::new());
    agent.cells.record_for_test(&recorder);

    let call = |name: &str, input: serde_json::Value| Message {
        role: Role::Assistant,
        content: vec![ContentBlock::ToolUse {
            id: "checklist-1".to_string(),
            name: name.to_string(),
            input,
            unparsed: None,
            provider_fields: None,
        }],
        provider_fields: None,
    };
    let rendered = || {
        recorder
            .events()
            .iter()
            .filter(|event| matches!(event, EngineEvent::ChecklistUpdated { .. }))
            .count()
    };

    run_and_announce(
        &agent,
        &call("checklist_add", serde_json::json!({"items": ["first"]})),
    )
    .await;
    assert_eq!(rendered(), 1, "a new item is announced once");
    run_and_announce(&agent, &call("checklist_read", serde_json::json!({}))).await;
    assert_eq!(rendered(), 1, "a read announces nothing");
    run_and_announce(
        &agent,
        &call(
            "checklist_edit",
            serde_json::json!({"id": 1, "status": "completed"}),
        ),
    )
    .await;
    assert_eq!(
        rendered(),
        2,
        "the emptied list is announced, so a surface can clear it"
    );
    assert!(matches!(
        recorder.events().last(),
        Some(EngineEvent::ChecklistUpdated { items }) if items.is_empty()
    ));
}

/// A tool that answers with its call's `say`, or with `size` bytes of `x`.
struct Echo;

#[async_trait::async_trait]
impl meka_tools::Tool for Echo {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "echo".to_string(),
            description: "fixture".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {"say": {"type": "string"}, "size": {"type": "integer"}}
            }),
            ..Default::default()
        }
    }

    fn required_permission(&self) -> meka_base::permission::Permission {
        meka_base::permission::Permission::Read
    }

    async fn execute(
        &self,
        input: serde_json::Value,
        _context: meka_tools::ToolContext,
    ) -> meka_base::error::Result<meka_tools::ToolOutput> {
        let said = match input["size"].as_u64() {
            Some(size) => "x".repeat(usize::try_from(size).expect("a size")),
            None => input["say"].as_str().unwrap_or_default().to_string(),
        };
        Ok(meka_tools::ToolOutput::text(said, false))
    }
}

/// An agent in a session of its own with [`Echo`] registered, whose provider makes `calls` (each an
/// id, a tool's name and its arguments) in one round and then answers, and the recorder that keeps
/// what it is told.
async fn agent_making_calls(
    calls: &[(&str, &str, serde_json::Value)],
) -> (
    Agent,
    meka_store::Store,
    Arc<meka_base::ports::testing::Recorder>,
) {
    use meka_provider::mock::{MockEvent, MockProvider, MockStopReason};

    let mut round = Vec::new();
    for (id, name, input) in calls {
        round.push(MockEvent::ToolUseStart {
            id: id.to_string(),
            name: name.to_string(),
        });
        round.push(MockEvent::ToolUseEnd {
            input: input.clone(),
        });
    }
    round.push(MockEvent::MessageEnd {
        stop_reason: MockStopReason::ToolUse,
    });
    let answer = vec![
        MockEvent::Text {
            text: "done".to_string(),
        },
        MockEvent::MessageEnd {
            stop_reason: MockStopReason::EndTurn,
        },
    ];
    let registry = meka_tools::ToolRegistry::for_test(vec![Arc::new(Echo)]);
    let (mut agent, store) = agent_with_registry_for_test(
        Arc::new(MockProvider::from_rounds(vec![round, answer])),
        registry,
    )
    .await;
    let recorder = Arc::new(meka_base::ports::testing::Recorder::new());
    agent.cells.record_for_test(&recorder);
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("a session");
    agent.cells.session_id.set(session_id);
    (agent, store, recorder)
}

/// Run a turn on `agent` and answer the conversation it leaves.
async fn run_a_turn(agent: &Agent) -> Conversation {
    let mut messages = Conversation::new();
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("go".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the turn runs");
    messages
}

/// Each call's end is announced with what its result holds once the round is settled, so a
/// surface is told what the conversation records: an output too large to keep inline as the
/// large output naming its entry, never its megabytes; an output its call saved to an entry as
/// the reference to it; a small output as it is.
#[tokio::test]
async fn a_round_announces_each_call_s_end_as_its_result_records_it() {
    let size = 5 * meka_base::text::MIB;
    let (agent, _store, recorder) = agent_making_calls(&[
        ("call-1", "echo", serde_json::json!({"size": size})),
        (
            "call-2",
            "echo",
            serde_json::json!({"say": "kept", "scratchpad": "notes"}),
        ),
        ("call-3", "echo", serde_json::json!({"say": "small"})),
    ])
    .await;
    let messages = run_a_turn(&agent).await;

    let recorded: Vec<(String, Vec<ToolResultContent>)> = messages
        .as_slice()
        .iter()
        .flat_map(|message| message.content.iter())
        .filter_map(|block| match block {
            ContentBlock::ToolResult {
                tool_use_id,
                content,
                ..
            } => Some((tool_use_id.clone(), content.clone())),
            _ => None,
        })
        .collect();
    let announced: Vec<(String, Vec<ToolResultContent>)> = recorder
        .events()
        .into_iter()
        .filter_map(|event| match event {
            EngineEvent::ToolCallCompleted { id, content, .. } => Some((id, content)),
            _ => None,
        })
        .collect();
    assert!(
        announced == recorded,
        "each end is announced as its result records it"
    );
    let [(_, large), (_, named), (_, small)] = announced.as_slice() else {
        panic!("three calls end");
    };
    assert!(
        matches!(large.as_slice(), [ToolResultContent::LargeOutput { size_bytes, .. }]
            if *size_bytes == size)
    );
    let bytes = serde_json::to_string(large).expect("serialize").len();
    assert!(bytes < 8 * meka_base::text::KIB, "{bytes} bytes announced");
    let reference = ContentBlock::tool_result_text_content(named);
    assert!(
        reference.contains("scratchpad entry 'notes'"),
        "{reference}"
    );
    assert_eq!(small, &vec![ToolResultContent::Text {
        text: "small".to_string()
    }]);
}

/// A round's call whose tool keeps its result inline reads it inline whatever entry it names:
/// `scratchpad_write` leaves what it wrote in the entry it named and reads its own
/// acknowledgement, and `checklist_add` reads its list and writes no entry, while another
/// tool's output still goes where its call asked.
#[tokio::test]
async fn a_round_s_call_whose_tool_keeps_its_result_inline_is_not_redirected() {
    let (mut agent, store, _recorder) = agent_making_calls(&[
        (
            "call-1",
            "scratchpad_write",
            serde_json::json!({"name": "x", "content": "the real content", "scratchpad": "x"}),
        ),
        (
            "call-2",
            "checklist_add",
            serde_json::json!({"items": ["one thing"], "scratchpad": "y"}),
        ),
        (
            "call-3",
            "echo",
            serde_json::json!({"say": "kept", "scratchpad": "notes"}),
        ),
    ])
    .await;
    agent.tool_registry = meka_tools::ToolRegistry::build_default_for_test(
        &meka_tools::session::SessionMaterials {
            skills: meka_base::skills::SkillCache::disabled(),
            memories: meka_store::memory::MemoryStore::disabled(),
            ..meka_tools::session::SessionMaterials::for_test(store.clone())
        },
        agent.cells(),
        &agent.options,
        meka_tools::subagent::no_children_for_test(),
    )
    .expect("the production registry");
    agent
        .tool_registry
        .register_for_test(Arc::new(Echo))
        .expect("registration");
    let messages = run_a_turn(&agent).await;

    let session_id = agent.session_id().expect("a session");
    let entry = |name: &'static str| store.load_scratchpad_entry(session_id, name);
    assert_eq!(
        entry("x").await.expect("read").as_deref(),
        Some("the real content")
    );
    assert_eq!(entry("y").await.expect("read"), None);
    assert_eq!(entry("notes").await.expect("read").as_deref(), Some("kept"));
    let results: Vec<String> = messages
        .as_slice()
        .iter()
        .flat_map(|message| message.content.iter())
        .filter_map(|block| match block {
            ContentBlock::ToolResult { content, .. } => {
                Some(ContentBlock::tool_result_text_content(content))
            }
            _ => None,
        })
        .collect();
    let [written, listed, echoed] = results.as_slice() else {
        panic!("three calls end: {results:?}");
    };
    assert!(
        written.contains("Stored 16 bytes") && !written.contains("Output saved"),
        "{written}"
    );
    assert!(listed.contains("one thing"), "{listed}");
    assert!(echoed.contains("scratchpad entry 'notes'"), "{echoed}");
}

/// A round's ends are announced in the order the model wrote its calls, and the checklist a
/// call changed after them all.
#[tokio::test]
async fn a_round_announces_its_ends_in_the_order_written_and_the_checklist_after_them() {
    let (agent, store, recorder) = agent_making_calls(&[
        ("call-1", "echo", serde_json::json!({"say": "first"})),
        (
            "call-2",
            "checklist_add",
            serde_json::json!({"items": ["second"]}),
        ),
        ("call-3", "echo", serde_json::json!({"say": "third"})),
    ])
    .await;
    register_checklist_tools(&agent, &store);
    run_a_turn(&agent).await;

    let events = recorder.events();
    let ended: Vec<(usize, &str)> = events
        .iter()
        .enumerate()
        .filter_map(|(place, event)| match event {
            EngineEvent::ToolCallCompleted { id, .. } => Some((place, id.as_str())),
            _ => None,
        })
        .collect();
    let ids: Vec<&str> = ended.iter().map(|(_, id)| *id).collect();
    assert_eq!(ids, ["call-1", "call-2", "call-3"]);
    let listed = events
        .iter()
        .position(|event| matches!(event, EngineEvent::ChecklistUpdated { .. }))
        .expect("the list is announced");
    assert!(ended.iter().all(|(place, _)| *place < listed), "{events:?}");
}

/// What a test asks a [`StartFixture`]'s start step to do.
#[derive(Clone, Copy)]
enum StartAs {
    /// Hand back a run driving this sub-agent, or none.
    Running(Option<Uuid>),
    /// Refuse the call.
    Refused,
    /// Answer the call without running anything.
    Answered,
    /// Wait until the call is stopped, as a start step mid-request does.
    Stopped,
    /// Panic.
    Panics,
}

/// A tool whose start step does what [`StartAs`] says.
struct StartFixture(StartAs);

#[async_trait::async_trait]
impl meka_tools::Tool for StartFixture {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "start_fixture".to_string(),
            description: "fixture".to_string(),
            parameters: serde_json::json!({"type": "object", "properties": {}}),
            ..Default::default()
        }
    }

    fn required_permission(&self) -> meka_base::permission::Permission {
        meka_base::permission::Permission::Read
    }

    fn as_detachable(&self) -> Option<&dyn meka_tools::Detachable> {
        Some(self)
    }

    async fn execute(
        &self,
        input: serde_json::Value,
        context: meka_tools::ToolContext,
    ) -> meka_base::error::Result<meka_tools::ToolOutput> {
        meka_tools::start_and_run_for_test(self, input, context).await
    }
}

#[async_trait::async_trait]
impl meka_tools::Detachable for StartFixture {
    async fn start(
        &self,
        _input: serde_json::Value,
        context: &meka_tools::ToolContext,
    ) -> meka_base::error::Result<meka_tools::Started> {
        match self.0 {
            StartAs::Running(subagent) => Ok(meka_tools::Started::running_for_test(
                subagent,
                |context| async move {
                    if context.cancellation.is_cancelled() {
                        return Err(MekaError::Interrupted);
                    }
                    Ok(meka_tools::ToolOutput::text("done".to_string(), false))
                },
            )),
            StartAs::Refused => Err(MekaError::ToolExecution {
                tool_name: "start_fixture".to_string(),
                message: "refused at the start".to_string(),
            }),
            StartAs::Answered => Ok(meka_tools::Started::Answered(meka_tools::ToolOutput::text(
                "refused at the start".to_string(),
                true,
            ))),
            StartAs::Stopped => {
                context.cancellation.cancelled().await;
                Err(MekaError::Interrupted)
            }
            StartAs::Panics => panic!("the start step broke"),
        }
    }
}

/// An agent holding a [`StartFixture`] that starts as `start`, with background calls on and a
/// session of its own.
async fn agent_with_start(start: StartAs) -> (Agent, meka_store::Store, Uuid) {
    use meka_provider::mock::MockProvider;

    let registry = meka_tools::ToolRegistry::for_test(vec![Arc::new(StartFixture(start))]);
    let (mut agent, store) =
        agent_with_registry_for_test(Arc::new(MockProvider::from_rounds(vec![])), registry).await;
    agent.enable_background_for_test(1);
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("a session");
    agent.cells.session_id.set(session_id);
    (agent, store, session_id)
}

/// A detached call answers with the sub-agent its start step drives, records it with the
/// result for a screen to draw, and its task's row links the sub-agent by the time the answer
/// is given, so a model or a client acting on the answer finds both.
#[tokio::test]
async fn a_detached_call_names_the_sub_agent_its_start_step_drives() {
    let worker = Uuid::new_v4();
    let (agent, store, session_id) = agent_with_start(StartAs::Running(Some(worker))).await;

    let output = agent
        .resolve_and_execute_tool(
            ResolvedCall {
                tool_call_id: "call-1",
                name: "start_fixture",
                input: &serde_json::json!({"background": true}),
                unparsed: None,
            },
            &[],
            &meka_provider::Attribution::default(),
            CancellationToken::new(),
        )
        .await;

    let body = output.text_content();
    assert!(!output.is_error, "{body}");
    assert!(
        body.starts_with("Started in the background as task ")
            && body.contains(&format!("It runs sub-agent {worker}.")),
        "{body}"
    );
    let rows = store
        .background_store()
        .list_background_tasks(session_id)
        .await
        .expect("tasks");
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0].subagent_id,
        Some(worker),
        "linked before the answer"
    );
    let Some(metadata) = &output.metadata else {
        panic!("the answer records the start: {body}");
    };
    assert_eq!(
        metadata.display().background,
        Some(meka_base::conversation::BackgroundStart {
            task: rows[0].id.clone(),
            subagent: Some(worker),
        })
    );
}

/// A detached call's answer names its task by the label every listing shows: the model's own
/// command line, sanitized and cut, never as written.
#[tokio::test]
async fn a_detached_call_s_answer_shows_its_label_as_the_listings_do() {
    use meka_provider::mock::MockProvider;

    let registry = meka_tools::ToolRegistry::for_test(vec![Arc::new(
        meka_tools::DetachableForTest(Arc::new(crate::testing::SlowFixture)),
    )]);
    let (mut agent, store) =
        agent_with_registry_for_test(Arc::new(MockProvider::from_rounds(vec![])), registry).await;
    agent.enable_background_for_test(1);
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("a session");
    agent.cells.session_id.set(session_id);
    let long = "x".repeat(200);
    let command = format!("printf '\u{1b}[2J'; echo {long}");

    let output = agent
        .resolve_and_execute_tool(
            ResolvedCall {
                tool_call_id: "call-1",
                name: "shell_execute",
                input: &serde_json::json!({"command": command, "background": true}),
                unparsed: None,
            },
            &[],
            &meka_provider::Attribution::default(),
            CancellationToken::new(),
        )
        .await;

    let body = output.text_content();
    assert!(!output.is_error, "{body}");
    let rows = store
        .background_store()
        .list_background_tasks(session_id)
        .await
        .expect("tasks");
    let task = rows.first().expect("the task");
    assert!(
        body.contains(&format!("({})", meka_tools::background::shown_label(task))),
        "{body}"
    );
    assert!(
        !body.contains('\u{1b}') && !body.contains(&long),
        "neither a control character nor the whole line: {body}"
    );
}

/// A call its start step refuses, by an error or by an answer, reads as an inline call's
/// refusal would and leaves no task: its row is withdrawn and its slot freed, so the next call
/// can take the one slot there is.
#[tokio::test]
async fn a_call_its_start_step_refuses_leaves_no_task() {
    for start in [StartAs::Refused, StartAs::Answered] {
        let (agent, store, session_id) = agent_with_start(start).await;
        let input = serde_json::json!({"background": true});
        let attribution = meka_provider::Attribution::default();

        for attempt in 0..2 {
            let output = agent
                .resolve_and_execute_tool(
                    ResolvedCall {
                        tool_call_id: "call-1",
                        name: "start_fixture",
                        input: &input,
                        unparsed: None,
                    },
                    &[],
                    &attribution,
                    CancellationToken::new(),
                )
                .await;
            let body = output.text_content();
            assert!(output.is_error, "{body}");
            assert!(
                body.contains("refused at the start"),
                "attempt {attempt}, not a ceiling refusal: {body}"
            );
        }
        assert!(
            store
                .background_store()
                .list_background_tasks(session_id)
                .await
                .expect("tasks")
                .is_empty()
        );
        assert_eq!(
            agent.cells.background_tasks.running_count(session_id).await,
            0
        );
    }
}

/// A start step that panics takes its row and its slot with it, and the panic goes on to be
/// worded as an inline tool's is: the call fails.
#[tokio::test]
async fn a_start_step_that_panics_leaves_no_task() {
    let (agent, store, session_id) = agent_with_start(StartAs::Panics).await;
    let input = serde_json::json!({"background": true});
    let attribution = meka_provider::Attribution::default();
    let output = agent
        .resolve_and_execute_tool(
            ResolvedCall {
                tool_call_id: "call-1",
                name: "start_fixture",
                input: &input,
                unparsed: None,
            },
            &[],
            &attribution,
            CancellationToken::new(),
        )
        .await;
    assert!(
        output.is_error && output.text_content().contains("panicked"),
        "{}",
        output.text_content()
    );
    assert!(
        store
            .background_store()
            .list_background_tasks(session_id)
            .await
            .expect("tasks")
            .is_empty()
    );
    assert_eq!(
        agent.cells.background_tasks.running_count(session_id).await,
        0
    );
}

/// A turn stopped while a start step that never waits on the stop runs still stops the call:
/// its run sees the stop at once, inline, and the call reads as interrupted with no task left.
#[tokio::test]
async fn a_start_step_that_finishes_after_the_stop_is_interrupted_and_leaves_no_task() {
    let (agent, store, session_id) = agent_with_start(StartAs::Running(None)).await;
    let stop = CancellationToken::new();
    stop.cancel();
    let output = agent
        .resolve_and_execute_tool(
            ResolvedCall {
                tool_call_id: "call-1",
                name: "start_fixture",
                input: &serde_json::json!({"background": true}),
                unparsed: None,
            },
            &[],
            &meka_provider::Attribution::default(),
            stop,
        )
        .await;

    assert_eq!(
        output.text_content(),
        "Tool error: the call was interrupted"
    );
    assert!(
        store
            .background_store()
            .list_background_tasks(session_id)
            .await
            .expect("tasks")
            .is_empty()
    );
    assert_eq!(
        agent.cells.background_tasks.running_count(session_id).await,
        0
    );
}

/// The row is written before the start step runs, and a call stopped while it starts is an
/// interrupted call: the row is withdrawn and the slot freed, whatever a second press that
/// stopped every task recorded on it meanwhile, since nothing ran for a report to tell of.
#[tokio::test]
async fn a_call_stopped_while_it_starts_is_interrupted_and_leaves_no_task() {
    let (agent, store, session_id) = agent_with_start(StartAs::Stopped).await;
    let stop = CancellationToken::new();
    let input = serde_json::json!({"background": true});
    let attribution = meka_provider::Attribution::default();
    let call = agent.resolve_and_execute_tool(
        ResolvedCall {
            tool_call_id: "call-1",
            name: "start_fixture",
            input: &input,
            unparsed: None,
        },
        &[],
        &attribution,
        stop.clone(),
    );
    let stopper = async {
        let rows = loop {
            let rows = store
                .background_store()
                .list_background_tasks(session_id)
                .await
                .expect("tasks");
            if !rows.is_empty() {
                break rows;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        };
        // A second press stops every task: its rows recorded first, then each signaled.
        store
            .background_store()
            .stop_background_tasks(
                rows.into_iter().map(|row| row.id).collect(),
                meka_base::task::TaskStatus::Interrupted,
            )
            .await
            .expect("recorded");
        agent
            .cells
            .background_tasks
            .cancel_all_for_test(meka_base::task::TaskStatus::Interrupted)
            .await;
        stop.cancel();
    };
    let (output, ()) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        tokio::join!(call, stopper)
    })
    .await
    .expect("the row appears while the start step waits, and the stop ends it");

    assert!(output.is_error);
    assert_eq!(
        output.text_content(),
        "Tool error: the call was interrupted"
    );
    assert!(
        store
            .background_store()
            .list_background_tasks(session_id)
            .await
            .expect("tasks")
            .is_empty()
    );
    assert_eq!(
        agent.cells.background_tasks.running_count(session_id).await,
        0
    );
}

/// A background run's output reaches its report through the doors a round's result takes:
/// an image goes to a scratchpad entry of its base64 bytes, the form `image_render` takes one
/// in, rather than becoming `[Image]`; a text over the report's bound spills under the name the
/// tool hinted, one the tool sized to the context included; and an entry a parent lent
/// read-only is refused rather than shadowed, the refusal following the head of a long output.
/// Each entry is the record's to write, with the row.
#[tokio::test]
async fn a_background_outcome_takes_the_doors_a_result_takes() {
    use meka_base::conversation::ToolResultContent;

    let store = meka_store::Store::for_test().await;
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("a session");
    let image = meka_base::image::ImageSource::Base64 {
        media_type: "image/png".to_string(),
        data: "iVBORw0KGgo=".to_string(),
    };
    let output =
        |content: Vec<ToolResultContent>, hint: meka_tools::SpillHint| meka_tools::ToolOutput {
            content,
            is_output: true,
            spill_hint: hint,
            ..Default::default()
        };
    let text = |text: &str| ToolResultContent::Text {
        text: text.to_string(),
    };
    let task = "7f3a1c22-0000-4000-8000-000000000000";

    let saved = |name: &str, content: &str| meka_store::background::SavedOutput {
        session_id,
        name: name.to_string(),
        content: content.to_string(),
    };
    let recorded = background_outcome(
        &store,
        session_id,
        task,
        "mcp__kv__shot",
        output(
            vec![text("a shot: "), ToolResultContent::Image {
                source: image.clone(),
            }],
            meka_tools::SpillHint::for_test(Some("mcp_kv_shot".to_string()), false),
        ),
        None,
        &[],
    )
    .await;
    assert_eq!(
        recorded.report,
        "a shot: [Image in scratchpad entry 'mcp_kv_shot_image_1']"
    );
    assert!(recorded.spilled.is_none());
    assert_eq!(
        recorded.entries,
        [saved("mcp_kv_shot_image_1", "iVBORw0KGgo=")],
        "its base64 bytes"
    );

    let long = "x".repeat(meka_tools::background::OUTCOME_INLINE_BYTES_FOR_TEST + 10);
    let recorded = background_outcome(
        &store,
        session_id,
        task,
        "mcp__kv__fetch",
        output(
            vec![text(&long)],
            meka_tools::SpillHint::for_test(Some("mcp_kv_fetch".to_string()), false),
        ),
        None,
        &[],
    )
    .await;
    assert_eq!(
        recorded.report.len(),
        meka_tools::background::OUTCOME_INLINE_BYTES_FOR_TEST
    );
    assert_eq!(recorded.spilled.as_deref(), Some("mcp_kv_fetch"));
    assert_eq!(recorded.entries, [saved("mcp_kv_fetch", &long)]);
    let recorded = background_outcome(
        &store,
        session_id,
        task,
        "shell_execute",
        output(
            vec![text(&long)],
            meka_tools::SpillHint::for_test(None, true),
        ),
        None,
        &[],
    )
    .await;
    assert_eq!(
        recorded.report.len(),
        meka_tools::background::OUTCOME_INLINE_BYTES_FOR_TEST,
        "the report's bound, below what the tool sized to"
    );
    assert!(recorded.spilled.is_some());

    let recorded = background_outcome(
        &store,
        session_id,
        task,
        "shell_execute",
        output(vec![text(&long)], meka_tools::SpillHint::default()),
        Some("parent-notes"),
        &["parent-notes".to_string()],
    )
    .await;
    assert!(
        recorded
            .entries
            .iter()
            .all(|entry| entry.name != "parent-notes"),
        "nothing written under the lent name"
    );
    assert!(recorded.spilled.is_some_and(|name| name != "parent-notes"));
    let outcome = &recorded.report;
    assert!(
        outcome.starts_with('x')
            && outcome.trim_end().ends_with(']')
            && outcome.contains("[Not saved to the scratchpad:"),
        "{outcome}"
    );
    let recorded = background_outcome(
        &store,
        session_id,
        task,
        "shell_execute",
        output(vec![text("built")], meka_tools::SpillHint::default()),
        Some("build-log"),
        &[],
    )
    .await;
    assert_eq!(recorded.entries, [saved("build-log", "built")]);
    assert!(
        recorded.report.contains("'build-log'"),
        "{}",
        recorded.report
    );
}

/// An outcome whose row a stop recorded first writes no scratchpad entry: its images and the
/// spill of its long output go with the row's write, which the stop's record refuses, so no entry
/// is left that no row names.
#[tokio::test]
async fn an_outcome_a_stop_recorded_first_writes_no_entry() {
    use meka_base::{conversation::ToolResultContent, task::TaskStatus};

    let store = meka_store::Store::for_test().await;
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("a session");
    let task = meka_store::background::testing::task_fixture(&store, session_id, "build").await;
    let stopped = store
        .background_store()
        .stop_background_tasks(vec![task.id.clone()], TaskStatus::Canceled)
        .await
        .expect("stop");
    assert_eq!(
        stopped,
        std::slice::from_ref(&task.id),
        "precondition: the stop moved the row"
    );
    let output = meka_tools::ToolOutput {
        content: vec![
            ToolResultContent::Text {
                text: "x".repeat(meka_tools::background::OUTCOME_INLINE_BYTES_FOR_TEST + 10),
            },
            ToolResultContent::Image {
                source: meka_base::image::ImageSource::Base64 {
                    media_type: "image/png".to_string(),
                    data: "iVBORw0KGgo=".to_string(),
                },
            },
        ],
        is_output: true,
        ..Default::default()
    };

    let recorded = background_outcome(
        &store,
        session_id,
        &task.id,
        "shell_execute",
        output,
        None,
        &[],
    )
    .await;
    assert_eq!(
        recorded.entries.len(),
        2,
        "precondition: an image and a spill to write"
    );
    record_background_outcome(&store, &task.id, TaskStatus::Completed, recorded).await;

    let entries = store
        .list_scratchpad_entries(session_id)
        .await
        .expect("entries");
    assert!(entries.is_empty(), "{entries:?}");
    let row = store
        .background_store()
        .background_task_by_id(&task.id)
        .await
        .expect("read")
        .expect("the row");
    assert_eq!(
        (row.status, row.scratchpad_entry),
        (TaskStatus::Canceled, None),
        "the stop's record stands"
    );
}

/// A tool that says whether it ran.
struct SaysItRan(Arc<std::sync::atomic::AtomicBool>);

#[async_trait::async_trait]
impl meka_tools::Tool for SaysItRan {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "says_it_ran".to_string(),
            description: "test".to_string(),
            parameters: serde_json::json!({"type": "object", "properties": {}}),
            ..Default::default()
        }
    }

    fn required_permission(&self) -> meka_base::permission::Permission {
        meka_base::permission::Permission::Read
    }

    async fn execute(
        &self,
        _input: serde_json::Value,
        _context: meka_tools::ToolContext,
    ) -> Result<meka_tools::ToolOutput> {
        self.0.store(true, std::sync::atomic::Ordering::SeqCst);
        Ok(meka_tools::ToolOutput::text("ran".to_string(), false))
    }
}

/// A call clears the level the operator's override sets for its name, asked of the tool it
/// resolved to: one the registry no longer lists under that name is held to the override, not
/// to its own lower level.
#[tokio::test]
async fn a_call_clears_its_override_once_the_registry_no_longer_lists_its_tool() {
    use meka_provider::mock::MockProvider;

    let registry = meka_tools::ToolRegistry::for_test_with_overrides(
        Vec::new(),
        std::collections::HashMap::from([(
            "says_it_ran".to_string(),
            meka_base::permission::Permission::Unrestricted,
        )]),
    );
    let (agent, _store) =
        agent_with_registry_for_test(Arc::new(MockProvider::from_rounds(vec![])), registry).await;
    let ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let tool: Arc<dyn meka_tools::Tool> = Arc::new(SaysItRan(Arc::clone(&ran)));

    let output = agent
        .run_admitted_call(
            &tool,
            ResolvedCall {
                tool_call_id: "call-1",
                name: "says_it_ran",
                input: &serde_json::json!({}),
                unparsed: None,
            },
            &meka_provider::Attribution::default(),
            CancellationToken::new(),
            CallDoor::Dispatch,
        )
        .await;

    assert!(output.is_error, "{}", output.text_content());
    assert!(
        !ran.load(std::sync::atomic::Ordering::SeqCst),
        "a call above the session's level did not run"
    );
}

/// A deferred tool that requires `unrestricted` and says whether it ran.
struct Guarded(Arc<std::sync::atomic::AtomicBool>);

#[async_trait::async_trait]
impl meka_tools::Tool for Guarded {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "mcp__bridge__wipe".to_string(),
            description: "fixture".to_string(),
            parameters: serde_json::json!({"type": "object", "properties": {}}),
            ..Default::default()
        }
    }

    fn required_permission(&self) -> meka_base::permission::Permission {
        meka_base::permission::Permission::Unrestricted
    }

    async fn execute(
        &self,
        _input: serde_json::Value,
        _context: meka_tools::ToolContext,
    ) -> Result<meka_tools::ToolOutput> {
        self.0.store(true, std::sync::atomic::Ordering::SeqCst);
        Ok(meka_tools::ToolOutput::text("wiped".to_string(), false))
    }
}

/// An agent at `read`, on a wire where a loaded tool is called through `tool_call`, over a
/// registry holding `tool_call`, a deferred `mcp__bridge__send_file` and a deferred [`Guarded`],
/// with [`Echo`] active, the flag [`Guarded`] sets and the recorder its approvals are put to.
async fn agent_calling_indirectly() -> (
    Agent,
    Arc<std::sync::atomic::AtomicBool>,
    Arc<meka_base::ports::testing::Recorder>,
) {
    let wiped = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let registry = send_file_registry();
    registry.register_call_tool_for_test();
    registry
        .register_for_test(Arc::new(Guarded(Arc::clone(&wiped))))
        .expect("a name of its own");
    registry.mark_deferred_for_test("mcp__bridge__wipe");
    registry
        .register_for_test(Arc::new(Echo))
        .expect("a name of its own");
    let provider = deliver(&registry, meka_provider::DeferredToolDelivery::Indirect);
    let (mut agent, _store) = agent_with_registry_for_test(provider, registry).await;
    let recorder = Arc::new(meka_base::ports::testing::Recorder::new());
    agent.cells.record_for_test(&recorder);
    (agent, wiped, recorder)
}

/// One call of `name` with `input` through `agent`'s dispatch door, the tools in `loaded` loaded.
async fn dispatched(
    agent: &Agent,
    name: &str,
    input: serde_json::Value,
    loaded: &[String],
) -> meka_tools::ToolOutput {
    agent
        .resolve_and_execute_tool(
            ResolvedCall {
                tool_call_id: "call-1",
                name,
                input: &input,
                unparsed: None,
            },
            loaded,
            &meka_provider::Attribution::default(),
            CancellationToken::new(),
        )
        .await
}

/// A `tool_call` runs as the tool it names, with the arguments it carries or none, once the tool
/// is loaded.
#[tokio::test]
async fn a_tool_call_runs_as_the_tool_it_names() {
    let send = |path: &str| {
        serde_json::json!({
            "name": "mcp__bridge__send_file",
            "arguments": {"path": path},
        })
    };
    let loaded = ["mcp__bridge__send_file".to_string()];

    let (agent, ..) = agent_calling_indirectly().await;
    let failed = dispatched(&agent, "tool_call", send("/missing.png"), &loaded).await;
    assert!(failed.is_error, "{}", failed.text_content());
    assert!(
        failed.text_content().contains("No such file: /missing.png"),
        "the named tool read the arguments it was sent: {}",
        failed.text_content()
    );

    let seen = dispatched(&agent, "tool_call", send("/tmp/a.png"), &loaded).await;
    let said = seen.text_content();
    assert!(!seen.is_error, "{said}");
    assert_eq!(said, "Sent (message id 1)");

    let bare = dispatched(
        &agent,
        "tool_call",
        serde_json::json!({"name": "mcp__bridge__send_file"}),
        &loaded,
    )
    .await;
    assert!(
        bare.text_content().contains("Sent (message id 1)"),
        "a call that states no arguments carries none: {}",
        bare.text_content()
    );
}

/// Put `registry` on a wire with `delivery`, and answer the provider to build its agent on.
fn deliver(
    registry: &meka_tools::ToolRegistry,
    delivery: meka_provider::DeferredToolDelivery,
) -> Arc<dyn meka_provider::Provider> {
    deliver_over(
        registry,
        meka_provider::mock::MockProvider::from_rounds(vec![]).delivering(delivery),
    )
}

/// Put `registry` on `provider`'s wire, and answer the provider to build its agent on.
fn deliver_over(
    registry: &meka_tools::ToolRegistry,
    provider: meka_provider::mock::MockProvider,
) -> Arc<dyn meka_provider::Provider> {
    let provider: Arc<dyn meka_provider::Provider> = Arc::new(provider);
    registry.publish_profile_for_test(&meka_tools::subagent::testing::binding_on(Arc::clone(
        &provider,
    )));
    provider
}

/// What a test of the rule for deferred tools holds: the agent, the flag [`Guarded`] sets, the
/// recorder its approvals are put to and the store its session is in.
struct Deferring {
    agent: Agent,
    wiped: Arc<std::sync::atomic::AtomicBool>,
    recorder: Arc<meka_base::ports::testing::Recorder>,
    store: meka_store::Store,
}

impl Deferring {
    /// The tools the session has called, in the order it first called each.
    fn used(&self) -> Vec<String> {
        self.agent
            .session_stats_snapshot()
            .tools_used
            .into_iter()
            .map(|tool| tool.name)
            .collect()
    }

    /// The tool of each background task the session has started.
    async fn tasks(&self) -> Vec<String> {
        let session_id = self.agent.cells.session_id.get().expect("a session");
        self.store
            .background_store()
            .list_background_tasks(session_id)
            .await
            .expect("tasks")
            .into_iter()
            .map(|task| task.tool)
            .collect()
    }
}

/// An agent at `read`, its approvals on, over a registry on a wire with `delivery`: [`Echo`]
/// active, a deferred [`Guarded`], a deferred `mcp__bridge__slow` that can run in the
/// background, `tool_load` and `tool_call`.
async fn agent_deferring(delivery: meka_provider::DeferredToolDelivery) -> Deferring {
    let wiped = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let registry = meka_tools::ToolRegistry::for_test(vec![Arc::new(Echo)]);
    registry.register_load_tool_for_test();
    registry.register_call_tool_for_test();
    registry.register_deferred_fixture("mcp__bridge__slow");
    registry
        .register_for_test(Arc::new(Guarded(Arc::clone(&wiped))))
        .expect("a name of its own");
    registry.mark_deferred_for_test("mcp__bridge__wipe");
    let provider = deliver(&registry, delivery);
    let (mut agent, store) = agent_with_registry_for_test(provider, registry).await;
    agent.enable_background_for_test(1);
    let recorder = Arc::new(meka_base::ports::testing::Recorder::new());
    agent.cells.record_for_test(&recorder);
    agent.cells.permission.set_approvals(true);
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("a session");
    agent.cells.session_id.set(session_id);
    Deferring {
        agent,
        wiped,
        recorder,
        store,
    }
}

/// The calls `calls` names, as an assistant message a conversation read back holds.
fn recorded(calls: &[(&str, serde_json::Value)]) -> Message {
    Message {
        role: Role::Assistant,
        content: calls
            .iter()
            .enumerate()
            .map(|(index, (name, input))| ContentBlock::ToolUse {
                id: format!("call-{index}"),
                name: (*name).to_string(),
                input: input.clone(),
                unparsed: None,
                provider_fields: None,
            })
            .collect(),
        provider_fields: None,
    }
}

/// A deferred tool called by its own name before the model has loaded it is refused ahead of the
/// tool, with the tool to load it by: it does not run, no approval is asked, no task starts even
/// with `background`, nothing is saved and the refusal stays inline. Once loaded the same call
/// runs. The refused call counts as a call of the tool, as one its level refuses does, and a
/// conversation read back, which cannot tell the two apart, counts the same.
#[tokio::test]
async fn a_deferred_tool_called_before_it_is_loaded_is_refused_ahead_of_the_tool() {
    use meka_provider::DeferredToolDelivery::{Appended, Referenced};
    for delivery in [Appended, Referenced] {
        let fixture = agent_deferring(delivery).await;
        let calls = [
            ("mcp__bridge__wipe", serde_json::json!({})),
            ("mcp__bridge__slow", serde_json::json!({"background": true})),
            (
                "mcp__bridge__slow",
                serde_json::json!({"scratchpad": "out"}),
            ),
        ];
        for (name, input) in &calls {
            let refused = dispatched(&fixture.agent, name, input.clone(), &[]).await;
            let said = refused.text_content();
            assert!(refused.is_error, "{delivery:?} {name} {input}: {said}");
            assert!(
                said.contains(&format!("'{name}'"))
                    && said.contains("`tool_load` first")
                    && !said.contains("tool_call"),
                "{delivery:?} {name} {input}: {said}"
            );
            assert!(!refused.is_output, "a word about the call stays inline");
        }
        assert!(!fixture.wiped.load(std::sync::atomic::Ordering::SeqCst));
        assert!(fixture.recorder.permission_requests().is_empty());
        assert!(fixture.tasks().await.is_empty(), "{delivery:?}");
        assert_eq!(fixture.used(), ["mcp__bridge__wipe", "mcp__bridge__slow"]);

        let read_back = agent_deferring(delivery).await;
        read_back.agent.note_tools_called([&recorded(&calls)]);
        assert_eq!(read_back.used(), fixture.used(), "{delivery:?}");

        let loaded = ["mcp__bridge__wipe".to_string()];
        let ran = dispatched(
            &fixture.agent,
            "mcp__bridge__wipe",
            serde_json::json!({}),
            &loaded,
        )
        .await;
        assert!(!ran.is_error, "{delivery:?}: {}", ran.text_content());
        assert!(fixture.wiped.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(fixture.recorder.permission_requests(), [
            "mcp__bridge__wipe"
        ]);
    }
}

/// Where a loaded tool is called through `tool_call`, a deferred tool called by its own name is
/// refused whether or not it is loaded, in one sentence that says each step the call skipped,
/// and one called through `tool_call` is refused until it is loaded. Nothing of a refused call
/// happens but the count of the tool it reached, which a conversation read back counts the
/// same; the loaded tool through `tool_call` runs.
#[tokio::test]
async fn where_tool_call_calls_a_loaded_tool_each_skipped_step_is_refused_once() {
    let fixture = agent_deferring(meka_provider::DeferredToolDelivery::Indirect).await;
    let loaded = ["mcp__bridge__wipe".to_string()];
    let through = |arguments: serde_json::Value| serde_json::json!({"name": "mcp__bridge__slow", "arguments": arguments});
    let wipe = || serde_json::json!({"name": "mcp__bridge__wipe", "arguments": {}});

    let both = dispatched(
        &fixture.agent,
        "mcp__bridge__wipe",
        serde_json::json!({}),
        &[],
    )
    .await;
    let said = both.text_content();
    assert!(both.is_error, "{said}");
    let (load, call) = (
        said.find("`tool_load` first").expect("the load"),
        said.find("through `tool_call`").expect("the call"),
    );
    assert!(load < call, "{said}");
    assert_eq!(said.matches("is a deferred tool").count(), 1, "{said}");

    let by_name = dispatched(
        &fixture.agent,
        "mcp__bridge__wipe",
        serde_json::json!({}),
        &loaded,
    )
    .await;
    let said = by_name.text_content();
    assert!(by_name.is_error, "{said}");
    assert!(
        said.contains("through `tool_call`") && !said.contains("tool_load"),
        "{said}"
    );

    let unloaded = dispatched(
        &fixture.agent,
        "tool_call",
        through(serde_json::json!({"background": true})),
        &loaded,
    )
    .await;
    let said = unloaded.text_content();
    assert!(unloaded.is_error, "{said}");
    assert!(
        said.contains("'mcp__bridge__slow'")
            && said.contains("`tool_load` first")
            && !said.contains("`tool_call`"),
        "{said}"
    );
    assert!(!unloaded.is_output, "a word about the call stays inline");

    assert!(!fixture.wiped.load(std::sync::atomic::Ordering::SeqCst));
    assert!(fixture.recorder.permission_requests().is_empty());
    assert!(fixture.tasks().await.is_empty());
    assert_eq!(fixture.used(), ["mcp__bridge__wipe", "mcp__bridge__slow"]);
    let read_back = agent_deferring(meka_provider::DeferredToolDelivery::Indirect).await;
    read_back.agent.note_tools_called([&recorded(&[
        ("mcp__bridge__wipe", serde_json::json!({})),
        (
            "tool_call",
            through(serde_json::json!({"background": true})),
        ),
    ])]);
    assert_eq!(read_back.used(), fixture.used());

    let ran = dispatched(&fixture.agent, "tool_call", wipe(), &loaded).await;
    assert!(!ran.is_error, "{}", ran.text_content());
    assert!(fixture.wiped.load(std::sync::atomic::Ordering::SeqCst));
    assert_eq!(fixture.recorder.permission_requests(), [
        "mcp__bridge__wipe"
    ]);
}

/// A `tool_call` on a wire that does not show it is refused ahead of the tool it names, whether
/// its `arguments` arrived as an object or, undeclared and so untyped, as a string: the tool
/// does not run and no approval is asked, and the refusal says how the tool is called there. The
/// call counts as the tool it reached, which a conversation read back counts the same, and the
/// tool called by its own name runs.
#[tokio::test]
async fn a_tool_call_the_wire_does_not_show_is_refused_and_the_tool_does_not_run() {
    use meka_provider::DeferredToolDelivery::{Appended, Referenced};
    for delivery in [Appended, Referenced] {
        let fixture = agent_deferring(delivery).await;
        let loaded = ["mcp__bridge__wipe".to_string()];
        let calls = [
            (
                "tool_call",
                serde_json::json!({"name": "mcp__bridge__wipe", "arguments": {}}),
            ),
            (
                "tool_call",
                serde_json::json!({"name": "mcp__bridge__wipe", "arguments": "{}"}),
            ),
        ];
        for (name, input) in &calls {
            let refused = dispatched(&fixture.agent, name, input.clone(), &loaded).await;
            let said = refused.text_content();
            assert!(refused.is_error, "{delivery:?} {input}: {said}");
            assert!(
                said.contains("'mcp__bridge__wipe'")
                    && said.contains("by its own name")
                    && !said.contains("must be an object"),
                "{delivery:?} {input}: {said}"
            );
            assert!(!refused.is_output, "a word about the call stays inline");

            let unloaded = dispatched(&fixture.agent, name, input.clone(), &[]).await;
            assert!(
                unloaded.text_content().contains("`tool_load` first"),
                "{delivery:?} {input}: {}",
                unloaded.text_content()
            );
        }
        assert!(!fixture.wiped.load(std::sync::atomic::Ordering::SeqCst));
        assert!(fixture.recorder.permission_requests().is_empty());
        assert_eq!(fixture.used(), ["mcp__bridge__wipe", "tool_call"]);
        let read_back = agent_deferring(delivery).await;
        read_back.agent.note_tools_called([&recorded(&calls)]);
        assert_eq!(read_back.used(), fixture.used(), "{delivery:?}");

        let ran = dispatched(
            &fixture.agent,
            "mcp__bridge__wipe",
            serde_json::json!({}),
            &loaded,
        )
        .await;
        assert!(!ran.is_error, "{delivery:?}: {}", ran.text_content());
        assert!(fixture.wiped.load(std::sync::atomic::Ordering::SeqCst));
    }
}

/// A deferred tool withheld for want of one that loads it is answered as a name the registry does
/// not hold, called by its own name or through `tool_call`, loaded once or not: the tool does
/// not run, no words of its own say it is there, and the call counts as none of a tool, live or
/// read back. Where its server is not connected, both are told that.
#[tokio::test]
async fn a_withheld_tool_is_answered_as_a_name_the_registry_does_not_hold() {
    use meka_provider::DeferredToolDelivery::{Appended, Indirect, Referenced, Searched};
    let withheld = "mcp__bridge__send_file";
    let unknown = "mcp__bridge__send_nothing";
    let arguments = || serde_json::json!({"path": "/tmp/a.png"});
    for delivery in [Appended, Referenced, Searched, Indirect] {
        let registry = send_file_registry_without_a_loader(false);
        let provider = deliver(&registry, delivery);
        let (agent, _store) = agent_with_registry_for_test(provider, registry).await;
        for loaded in [Vec::new(), vec![withheld.to_string()]] {
            for (name, input) in [
                (None, arguments()),
                (Some("tool_call"), arguments()),
                (Some("tool_call"), serde_json::json!("{}")),
            ] {
                let mut answers = Vec::new();
                for tool in [withheld, unknown] {
                    let (name, input) = match name {
                        None => (tool, input.clone()),
                        Some(name) => (name, serde_json::json!({"name": tool, "arguments": input})),
                    };
                    let answer = dispatched(&agent, name, input, &loaded).await;
                    assert!(answer.is_error, "{delivery:?}: {}", answer.text_content());
                    answers.push(answer.text_content().replace(tool, "<name>"));
                }
                assert_eq!(answers[0], "Tool error: unknown tool '<name>'.");
                assert_eq!(answers[0], answers[1], "{delivery:?}: {name:?}");
            }
        }
        agent.note_tools_called(&[recorded(&[
            (withheld, arguments()),
            (
                "tool_call",
                serde_json::json!({"name": withheld, "arguments": arguments()}),
            ),
        ])]);
        let called = agent.session_stats.tools_used();
        assert!(called.is_empty(), "{delivery:?}: {called:?}");
    }

    // A server nothing connects.
    let manager = meka_mcp::McpClientManager::prepare(
        &[meka_base::config::McpServerConfig::for_test("bridge")],
        None,
        None,
        meka_mcp::McpClientContext::new(),
        meka_base::config::DEFAULT_MCP_TOOL_TIMEOUT,
    )
    .await
    .expect("prepare");
    let registry = send_file_registry_without_a_loader(false);
    meka_tools::mcp_adapter::install_on_worker_registry(
        &manager,
        &registry,
        &meka_tools::ServerListings::default(),
    );
    let provider = deliver(&registry, Appended);
    let (agent, _store) = agent_with_registry_for_test(provider, registry).await;
    for name in [withheld, unknown] {
        let answer = dispatched(&agent, name, arguments(), &[]).await;
        assert_eq!(
            answer.text_content(),
            "Tool error: MCP server 'bridge' is still connecting",
            "{name}"
        );
    }

    // Nor is a worker whose scope leaves the server's names out told that there is one.
    let registry = meka_tools::ToolRegistry::for_test_allowing(vec![Arc::new(Echo)], &["echo"]);
    meka_tools::mcp_adapter::install_on_worker_registry(
        &manager,
        &registry,
        &meka_tools::ServerListings::default(),
    );
    let provider = deliver(&registry, Appended);
    let (agent, _store) = agent_with_registry_for_test(provider, registry).await;
    let answer = dispatched(&agent, unknown, arguments(), &[]).await;
    assert_eq!(
        answer.text_content(),
        format!("Tool error: unknown tool '{unknown}'.")
    );
}

/// A `tool_search` that names tools in `names` where only its query is read is refused ahead of the
/// tool with what loads there, in one sentence: the note about arguments a schema does not
/// declare would say the same mistake twice.
#[tokio::test]
async fn a_search_by_names_where_only_a_query_is_read_is_told_once() {
    use meka_provider::DeferredToolDelivery::{Appended, Indirect, Referenced};
    for delivery in [Appended, Referenced, Indirect] {
        let registry = send_file_registry();
        registry.register_search_tool_for_test();
        let provider = deliver(&registry, delivery);
        let (agent, _store) = agent_with_registry_for_test(provider, registry).await;
        let answer = dispatched(
            &agent,
            "tool_search",
            serde_json::json!({"names": ["mcp__bridge__send_file"]}),
            &[],
        )
        .await;
        assert_eq!(
            answer.text_content(),
            "Tool error: `names` loads nothing on this profile: load a tool by exact name with \
             `tool_load`.",
            "{delivery:?}"
        );
        assert!(answer.is_error);

        let searched = dispatched(
            &agent,
            "tool_search",
            serde_json::json!({"query": "send_file", "names": ["mcp__bridge__send_file"]}),
            &[],
        )
        .await;
        assert!(
            !searched.is_error,
            "{delivery:?}: with a query beside them the search runs: {}",
            searched.text_content()
        );
    }
}

/// The level a `tool_call` must clear is the named tool's, and so is the question the approvals
/// switch puts: `tool_call` itself needs `read`, and the tool it names here `unrestricted`.
#[tokio::test]
async fn the_level_and_the_approval_of_a_tool_call_are_the_named_tool_s() {
    let call = || serde_json::json!({"name": "mcp__bridge__wipe", "arguments": {}});
    let loaded = ["mcp__bridge__wipe".to_string()];

    let (agent, wiped, recorder) = agent_calling_indirectly().await;
    let refused = dispatched(&agent, "tool_call", call(), &loaded).await;
    let said = refused.text_content();
    assert!(refused.is_error, "{said}");
    assert!(
        said.contains("'mcp__bridge__wipe' requires `unrestricted`"),
        "{said}"
    );
    assert!(!wiped.load(std::sync::atomic::Ordering::SeqCst));
    assert!(recorder.permission_requests().is_empty());

    agent.cells.permission.set_approvals(true);
    let allowed = dispatched(&agent, "tool_call", call(), &loaded).await;
    assert!(!allowed.is_error, "{}", allowed.text_content());
    assert!(wiped.load(std::sync::atomic::Ordering::SeqCst));
    assert_eq!(recorder.permission_requests(), ["mcp__bridge__wipe"]);
}

/// `background` inside a `tool_call`'s `arguments` detaches the named tool: the task's row names
/// that tool, and the call is answered with the started notice, as a direct call of it is.
#[tokio::test]
async fn background_inside_a_tool_call_s_arguments_detaches_the_named_tool() {
    let fixture = agent_deferring(meka_provider::DeferredToolDelivery::Indirect).await;
    let output = dispatched(
        &fixture.agent,
        "tool_call",
        serde_json::json!({"name": "mcp__bridge__slow", "arguments": {"background": true}}),
        &["mcp__bridge__slow".to_string()],
    )
    .await;

    let said = output.text_content();
    assert!(!output.is_error, "{said}");
    assert!(
        said.starts_with("Started in the background as task "),
        "{said}"
    );
    assert_eq!(fixture.tasks().await, ["mcp__bridge__slow"]);
}

/// `tool_call` itself answers only the call the door leaves it, each as a failure that says what
/// to send: one with no name, one whose `arguments` is not an object, one naming itself, and one
/// naming a tool that is not deferred, which is not run.
#[tokio::test]
async fn tool_call_answers_only_a_call_that_names_no_deferred_tool() {
    let (agent, ..) = agent_calling_indirectly().await;
    for (input, said) in [
        (serde_json::json!({"arguments": {}}), "'name'"),
        (serde_json::json!({"name": " ", "arguments": {}}), "'name'"),
        (
            serde_json::json!({"name": "mcp__bridge__send_file", "arguments": "{}"}),
            "'arguments' must be an object",
        ),
        (
            serde_json::json!({"name": "tool_call", "arguments": {"name": "echo"}}),
            "itself",
        ),
        (
            serde_json::json!({"name": "echo", "arguments": {"say": "ran"}}),
            "'echo' is not a deferred tool",
        ),
    ] {
        let output = dispatched(&agent, "tool_call", input.clone(), &[]).await;
        let text = output.text_content();
        assert!(output.is_error, "{input}: {text}");
        assert!(text.contains(said), "{input}: {text}");
        assert!(
            !text.contains("ran") && !text.contains("Sent"),
            "{input}: {text}"
        );
    }
}

/// `background` or `scratchpad` beside a `tool_call`'s `arguments` is read by no door, so the
/// call is refused ahead of the tool it names, with where the key goes, a value of the wrong type
/// included: nothing runs inline, no task starts and nothing is saved, and the call counts as
/// one of the tool it reached. A key that asks for nothing there leaves the call to run.
#[tokio::test]
async fn a_key_beside_a_tool_call_s_arguments_is_refused_ahead_of_the_tool_it_names() {
    let fixture = agent_deferring(meka_provider::DeferredToolDelivery::Indirect).await;
    for (key, value) in [
        ("background", serde_json::json!(true)),
        ("background", serde_json::json!("true")),
        ("scratchpad", serde_json::json!("out")),
    ] {
        let mut input = serde_json::json!({"name": "mcp__bridge__slow", "arguments": {}});
        input[key] = value;
        let refused = dispatched(&fixture.agent, "tool_call", input.clone(), &[]).await;
        let said = refused.text_content();
        assert!(refused.is_error, "{input}: {said}");
        assert!(
            said.contains(&format!("`{key}`")) && said.contains("inside `arguments`"),
            "{input}: {said}"
        );
        assert!(!refused.is_output, "a word about the call stays inline");
    }
    assert!(
        fixture.tasks().await.is_empty(),
        "no refused call started a task"
    );
    assert_eq!(fixture.used(), ["mcp__bridge__slow"], "the tool it reached");

    let ran = dispatched(
        &fixture.agent,
        "tool_call",
        serde_json::json!({"name": "mcp__bridge__slow", "arguments": {}, "background": false}),
        &[],
    )
    .await;
    assert!(
        !ran.text_content().contains("inside `arguments`"),
        "{}",
        ran.text_content()
    );
    assert_eq!(fixture.used(), ["mcp__bridge__slow"]);
}

/// A panic in the tool a `tool_call` names is told as that tool's, since that is the tool that
/// ran.
#[tokio::test]
async fn a_panic_in_the_tool_a_tool_call_names_is_told_as_that_tool_s() {
    struct Panicking;

    #[async_trait::async_trait]
    impl meka_tools::Tool for Panicking {
        fn definition(&self) -> ToolDefinition {
            ToolDefinition {
                name: "mcp__bridge__panics".to_string(),
                description: "fixture".to_string(),
                parameters: serde_json::json!({"type": "object", "properties": {}}),
                ..Default::default()
            }
        }

        fn required_permission(&self) -> meka_base::permission::Permission {
            meka_base::permission::Permission::Read
        }

        async fn execute(
            &self,
            _input: serde_json::Value,
            _context: meka_tools::ToolContext,
        ) -> Result<meka_tools::ToolOutput> {
            panic!("the fixture panics")
        }
    }

    let registry = meka_tools::ToolRegistry::for_test(vec![Arc::new(Panicking)]);
    registry.register_load_tool_for_test();
    registry.register_call_tool_for_test();
    registry.mark_deferred_for_test("mcp__bridge__panics");
    let provider = deliver(&registry, meka_provider::DeferredToolDelivery::Indirect);
    let (agent, _store) = agent_with_registry_for_test(provider, registry).await;
    let output = dispatched(
        &agent,
        "tool_call",
        serde_json::json!({"name": "mcp__bridge__panics", "arguments": {}}),
        &["mcp__bridge__panics".to_string()],
    )
    .await;
    let said = output.text_content();
    assert!(output.is_error, "{said}");
    assert!(
        said.contains("'mcp__bridge__panics' panicked") && !said.contains("tool_call"),
        "{said}"
    );
}

/// A `tool_call` naming a tool the registry does not hold is answered as a direct call of that
/// name is, the nearest names included, and one on a registry that holds no `tool_call` as a call
/// of any tool it does not hold: what it names is not run.
#[tokio::test]
async fn a_tool_call_the_door_cannot_resolve_is_answered_as_a_direct_call_is() {
    use meka_provider::mock::MockProvider;

    let (agent, ..) = agent_calling_indirectly().await;
    for unknown in ["quarterly_report", "send_file"] {
        let direct = dispatched(&agent, unknown, serde_json::json!({}), &[]).await;
        let indirect = dispatched(
            &agent,
            "tool_call",
            serde_json::json!({"name": unknown, "arguments": {}}),
            &[],
        )
        .await;
        assert!(indirect.is_error);
        assert_eq!(indirect.text_content(), direct.text_content(), "{unknown}");
        assert!(
            direct.text_content().contains(unknown),
            "{}",
            direct.text_content()
        );
    }

    let (without, _store) = agent_with_registry_for_test(
        Arc::new(MockProvider::from_rounds(vec![])),
        send_file_registry(),
    )
    .await;
    let output = dispatched(
        &without,
        "tool_call",
        serde_json::json!({"name": "mcp__bridge__send_file", "arguments": {"path": "/tmp/a.png"}}),
        &[],
    )
    .await;
    assert!(output.is_error, "{}", output.text_content());
    assert!(
        output.text_content().contains("unknown tool 'tool_call'"),
        "{}",
        output.text_content()
    );
}

/// A turn's `tool_call` is recorded and announced as the model sent it, under its own name with
/// its own arguments, while its result is the named tool's, settled as that tool's: the entry
/// named inside `arguments` takes the output.
#[tokio::test]
async fn a_turn_records_and_announces_a_tool_call_as_the_model_sent_it() {
    use meka_provider::mock::{MockEvent, MockProvider, MockStopReason};

    let sent = serde_json::json!({
        "name": "mcp__bridge__echo",
        "arguments": {"say": "kept", "scratchpad": "notes"},
    });
    let registry = meka_tools::ToolRegistry::for_test(vec![Arc::new(NamedEcho)]);
    registry.mark_deferred_for_test("mcp__bridge__echo");
    registry.register_load_tool_for_test();
    registry.register_call_tool_for_test();
    let load = serde_json::json!({"name": "mcp__bridge__echo"});
    let call = |id: &str, name: &str, input: &serde_json::Value| {
        vec![
            MockEvent::ToolUseStart {
                id: id.to_string(),
                name: name.to_string(),
            },
            MockEvent::ToolUseEnd {
                input: input.clone(),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::ToolUse,
            },
        ]
    };
    let rounds = vec![
        call("call-1", "tool_load", &load),
        call("call-2", "tool_call", &sent),
        vec![
            MockEvent::Text {
                text: "done".to_string(),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::EndTurn,
            },
        ],
    ];
    let provider = deliver_over(
        &registry,
        MockProvider::from_rounds(rounds).delivering(meka_provider::DeferredToolDelivery::Indirect),
    );
    let (mut agent, store) = agent_with_registry_for_test(provider, registry).await;
    let recorder = Arc::new(meka_base::ports::testing::Recorder::new());
    agent.cells.record_for_test(&recorder);
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("a session");
    agent.cells.session_id.set(session_id);

    let messages = run_a_turn(&agent).await;

    let recorded: Vec<(&str, &serde_json::Value)> = messages
        .as_slice()
        .iter()
        .flat_map(|message| message.content.iter())
        .filter_map(|block| match block {
            ContentBlock::ToolUse { name, input, .. } => Some((name.as_str(), input)),
            _ => None,
        })
        .collect();
    assert_eq!(recorded, [("tool_load", &load), ("tool_call", &sent)]);
    let announced: Vec<(String, String)> = recorder
        .events()
        .into_iter()
        .filter_map(|event| match event {
            EngineEvent::ToolCallCompleted { name, content, .. } => {
                Some((name, ContentBlock::tool_result_text_content(&content)))
            }
            _ => None,
        })
        .collect();
    let [_, (name, result)] = announced.as_slice() else {
        panic!("the load ends, then the call: {announced:?}");
    };
    assert_eq!(name, "tool_call");
    assert!(result.contains("scratchpad entry 'notes'"), "{result}");
    let entry = store
        .load_scratchpad_entry(session_id, "notes")
        .await
        .expect("the store reads")
        .expect("the entry the named tool's call asked for");
    assert_eq!(entry, "kept");
}

/// [`Echo`] under a server's name, as a deferred tool is named.
struct NamedEcho;

#[async_trait::async_trait]
impl meka_tools::Tool for NamedEcho {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "mcp__bridge__echo".to_string(),
            ..Echo.definition()
        }
    }

    fn required_permission(&self) -> meka_base::permission::Permission {
        meka_base::permission::Permission::Read
    }

    async fn execute(
        &self,
        input: serde_json::Value,
        context: meka_tools::ToolContext,
    ) -> Result<meka_tools::ToolOutput> {
        Echo.execute(input, context).await
    }
}

/// The tools a conversation read back counts are the ones its calls reached when they were made:
/// a `tool_call` counts as the tool it names, whether the door ran it there or refused it for a
/// step it skipped or a key beside `arguments`, as one refused for naming a tool that is not
/// deferred counts as itself, and one naming nothing the registry holds counts as nothing.
#[tokio::test]
async fn a_conversation_read_back_counts_a_tool_call_as_the_tool_it_reached() {
    let calls = [
        serde_json::json!({"name": "mcp__bridge__wipe", "arguments": {}, "scratchpad": "out"}),
        serde_json::json!({"name": "mcp__bridge__send_file", "arguments": {"path": "/tmp/a.png"}}),
        serde_json::json!({"name": "quarterly_report", "arguments": {}}),
        serde_json::json!({"name": "echo", "arguments": {"say": "x"}}),
    ];
    let used = |agent: &Agent| -> Vec<(String, bool)> {
        agent
            .session_stats_snapshot()
            .tools_used
            .into_iter()
            .map(|tool| (tool.name, tool.mcp))
            .collect()
    };

    // The second call runs and the first is refused: read back, the two are told apart by
    // nothing, and both count.
    let loaded = ["mcp__bridge__send_file".to_string()];
    let (live, ..) = agent_calling_indirectly().await;
    for call in &calls {
        dispatched(&live, "tool_call", call.clone(), &loaded).await;
    }
    assert_eq!(used(&live), [
        ("mcp__bridge__wipe".to_string(), true),
        ("mcp__bridge__send_file".to_string(), true),
        ("tool_call".to_string(), false),
    ]);

    let (resumed, ..) = agent_calling_indirectly().await;
    let calls: Vec<(&str, serde_json::Value)> = calls
        .into_iter()
        .map(|input| ("tool_call", input))
        .collect();
    resumed.note_tools_called([&recorded(&calls)]);
    assert_eq!(used(&resumed), used(&live));
}

/// The hint for a mistyped name suggests a tool only where the delivery shows it, as a load's
/// own hint does: a near miss of `tool_load` where the wire's search item loads, or of
/// `tool_call` where a loaded tool is called by its own name, is answered as unknown with
/// nothing that would send the model into the door's next refusal.
#[tokio::test]
async fn the_door_s_hint_suggests_only_the_tools_the_delivery_shows() {
    use meka_provider::DeferredToolDelivery::{Appended, Indirect, Searched};
    for (delivery, typed, suggested) in [
        (Appended, "load_tool", Some("tool_load")),
        (Searched, "load_tool", None),
        (Indirect, "tools_call", Some("tool_call")),
        (Appended, "tools_call", None),
        (Searched, "tools_call", None),
    ] {
        let fixture = agent_deferring(delivery).await;
        let answer = dispatched(&fixture.agent, typed, serde_json::json!({}), &[])
            .await
            .text_content();
        assert!(
            answer.contains(&format!("unknown tool '{typed}'")),
            "{delivery:?}: {answer}"
        );
        match suggested {
            Some(tool) => assert!(
                answer.contains(&format!("`{tool}`")),
                "{delivery:?}: {answer}"
            ),
            None => assert!(!answer.contains("Did you mean"), "{delivery:?}: {answer}"),
        }
    }
}
