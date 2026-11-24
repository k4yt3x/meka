use super::*;
use crate::agent::tests::{SendFileFixture, agent_with_registry_for_test, send_file_registry};

/// A result with nothing in it, as an MCP server's empty `content` arrives, is said as one,
/// with the failure flag it came with; a result with words in it is left alone.
#[test]
fn an_empty_result_says_it_returned_nothing() {
    let said = said_even_when_empty(
        "mcp__drive__sync",
        crate::tools::ToolOutput::text(String::new(), true),
    );
    assert!(said.is_error);
    assert!(matches!(
        said.content.as_slice(),
        [meka_base::conversation::ToolResultContent::Text { text }]
            if text == "mcp__drive__sync returned no output."
    ));
    let kept = said_even_when_empty(
        "file_read",
        crate::tools::ToolOutput::text("words".to_string(), false),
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
    use crate::provider::mock::MockProvider;

    struct Fixture(&'static str);

    #[async_trait::async_trait]
    impl crate::tools::Tool for Fixture {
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
            _context: crate::tools::ToolContext,
        ) -> meka_base::error::Result<crate::tools::ToolOutput> {
            match self.0 {
                "command" | "complaining" => {
                    Ok(crate::tools::ToolOutput::text("failed".to_string(), true))
                }
                "succeeding" => Ok(crate::tools::ToolOutput::text("done".to_string(), false)),
                _ => Err(meka_base::error::MekaError::ToolExecution {
                    tool_name: self.0.to_string(),
                    message: "refused".to_string(),
                }),
            }
        }
    }

    let registry = crate::tools::ToolRegistry::new();
    let names = ["command", "complaining", "succeeding", "refusing"];
    for name in names {
        registry
            .register(Arc::new(Fixture(name)))
            .expect("registration");
    }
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
            &crate::provider::Attribution::default(),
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
    use crate::provider::mock::MockProvider;

    struct Panicking;

    #[async_trait::async_trait]
    impl crate::tools::Tool for Panicking {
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
            _context: crate::tools::ToolContext,
        ) -> meka_base::error::Result<crate::tools::ToolOutput> {
            panic!("the fixture panics")
        }
    }

    let registry = crate::tools::ToolRegistry::new();
    registry
        .register(Arc::new(Panicking))
        .expect("registration");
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
            &crate::provider::Attribution::default(),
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
    use crate::provider::mock::MockProvider;

    struct Fixture {
        name: &'static str,
        required: meka_base::permission::Permission,
        unconfinable: bool,
    }

    #[async_trait::async_trait]
    impl crate::tools::Tool for Fixture {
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
            _context: crate::tools::ToolContext,
        ) -> meka_base::error::Result<crate::tools::ToolOutput> {
            Ok(crate::tools::ToolOutput::text(
                "dispatched".to_string(),
                false,
            ))
        }
    }

    let registry = crate::tools::ToolRegistry::new();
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
            .register(Arc::new(Fixture {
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
        .try_set(meka_base::permission::Permission::Workspace)
        .expect("workspace is enabled in this fixture");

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
                &crate::provider::Attribution::default(),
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
    use crate::provider::mock::MockProvider;

    struct Fixture(Arc<std::sync::atomic::AtomicBool>);

    #[async_trait::async_trait]
    impl crate::tools::Tool for Fixture {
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
            _context: crate::tools::ToolContext,
        ) -> meka_base::error::Result<crate::tools::ToolOutput> {
            self.0.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(crate::tools::ToolOutput::text("ran".to_string(), false))
        }
    }

    let ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let registry = crate::tools::ToolRegistry::new();
    registry
        .register(Arc::new(Fixture(Arc::clone(&ran))))
        .expect("registration");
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
            &crate::provider::Attribution::default(),
            CancellationToken::new(),
        )
        .await;
    assert!(output.is_error);
    assert_eq!(
        output.text_content(),
        "Tool call refused: invalid JSON arguments: EOF while parsing"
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
    use crate::provider::mock::MockProvider;

    struct Fixture;

    #[async_trait::async_trait]
    impl crate::tools::Tool for Fixture {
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
            _context: crate::tools::ToolContext,
        ) -> meka_base::error::Result<crate::tools::ToolOutput> {
            Ok(crate::tools::ToolOutput::text("ran".to_string(), false))
        }
    }

    let registry = crate::tools::ToolRegistry::new();
    registry
        .register(Arc::new(crate::tools::DetachableForTest(Arc::new(Fixture))))
        .expect("registration");
    // Deliberately no `enable_background`: the ceiling is zero, as on a default installation.
    let (mut agent, _store) =
        agent_with_registry_for_test(Arc::new(MockProvider::from_rounds(vec![])), registry).await;
    let frontend = Arc::new(meka_base::frontend::testing::RecordingFrontend::new());
    agent.cells.frontend = Arc::clone(&frontend) as Arc<dyn meka_base::frontend::Frontend>;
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
            &crate::provider::Attribution::default(),
            CancellationToken::new(),
        )
        .await;
    let body = output.text_content();
    assert!(output.is_error, "{body}");
    assert!(body.contains("background calls are disabled"), "{body}");
    assert!(
        frontend.permission_requests().is_empty(),
        "nobody is asked to approve a call that is refused anyway: {:?}",
        frontend.permission_requests()
    );
}

/// A failed call changed nothing, whatever it reports: the change a tool attached to a
/// failure is dropped at the result door, so no frontend draws it; a success keeps its own,
/// and a failed command keeps how it ended, which is a fact about the failure.
#[tokio::test]
async fn a_failed_call_carries_no_change() {
    struct Fixture {
        fails: bool,
    }

    #[async_trait::async_trait]
    impl crate::tools::Tool for Fixture {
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
            _context: crate::tools::ToolContext,
        ) -> meka_base::error::Result<crate::tools::ToolOutput> {
            Ok(
                crate::tools::ToolOutput::text("ran".to_string(), self.fails).with_metadata(
                    meka_base::frontend::ToolOutputMetadata::Diff {
                        path: None,
                        old_text: Some("before".to_string()),
                        new_text: Some("after".to_string()),
                    },
                ),
            )
        }
    }

    let context = || crate::tools::ToolContext::for_test(CancellationToken::new());
    let failed = Agent::run_tool(&Fixture { fails: true }, &serde_json::json!({}), context()).await;
    assert!(failed.is_error);
    assert!(
        failed.frontend_metadata.is_none(),
        "{:?}",
        failed.frontend_metadata
    );
    let succeeded =
        Agent::run_tool(&Fixture { fails: false }, &serde_json::json!({}), context()).await;
    assert!(succeeded.frontend_metadata.is_some());

    struct Exited;

    #[async_trait::async_trait]
    impl crate::tools::Tool for Exited {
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
            _context: crate::tools::ToolContext,
        ) -> meka_base::error::Result<crate::tools::ToolOutput> {
            Ok(
                crate::tools::ToolOutput::text("exit 7".to_string(), true).with_metadata(
                    meka_base::frontend::ToolOutputMetadata::CommandExit {
                        exit_code: Some(7),
                        signal: None,
                        reason: None,
                        closing: None,
                    },
                ),
            )
        }
    }

    let exited = Agent::run_tool(&Exited, &serde_json::json!({}), context()).await;
    assert!(
        matches!(
            exited.frontend_metadata,
            Some(meka_base::frontend::ToolOutputMetadata::CommandExit {
                exit_code: Some(7),
                ..
            })
        ),
        "{:?}",
        exited.frontend_metadata
    );
}

/// With `[shell].sandbox = false`, `shell_execute` at `read` is refused however the user
/// answers: an approved call runs at the level, and nothing can confine it there. Asking first
/// put a question to the user whose yes could not matter, the way `admit_detach` already
/// refuses a detached call ahead of the prompt. The refusal reaches the model unasked, in the
/// words `execute` would have used.
#[tokio::test]
async fn a_call_the_level_alone_refuses_is_not_asked_about() {
    use crate::provider::mock::MockProvider;

    let registry = crate::tools::ToolRegistry::new();
    registry
        .register(Arc::new(crate::tools::shell::ExecuteCommandTool {
            scope: meka_base::workspace::WriteScope::unconfined(),
            #[cfg(windows)]
            windows_grants: Arc::new(meka_base::sandbox::windows::WindowsGrants::default()),
            sandbox_capability: meka_base::sandbox::SandboxCapability::Unavailable,
            sandbox_backend: meka_base::config::SandboxBackend::Landlock,
            backend_probe: meka_base::sandbox::BackendProbe::Missing {
                reason: "test fixture".to_string(),
            },
            sandbox_enabled: false,
            site: crate::session::ToolSite::for_test()
                .with_permission(meka_base::permission::SharedPermission::new(
                    meka_base::permission::Permission::Read,
                    meka_base::permission::EnabledPermissions::ALL,
                ))
                .with_cwd(meka_base::workspace::cwd_for_test()),
        }))
        .expect("registration");
    let (mut agent, _store) =
        agent_with_registry_for_test(Arc::new(MockProvider::from_rounds(vec![])), registry).await;
    let frontend = Arc::new(meka_base::frontend::testing::RecordingFrontend::new());
    agent.cells.frontend = Arc::clone(&frontend) as Arc<dyn meka_base::frontend::Frontend>;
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
            &crate::provider::Attribution::default(),
            CancellationToken::new(),
        )
        .await;
    let body = output.text_content();
    assert!(output.is_error, "{body}");
    assert!(body.contains("`[shell].sandbox = false`"), "{body}");
    assert!(
        frontend.permission_requests().is_empty(),
        "nobody is asked to approve a call the level refuses anyway: {:?}",
        frontend.permission_requests()
    );
}

/// A call that never executed must not spend the tool's one advisory. Otherwise a permission
/// denial swallows the hint, and the retry after the user grants permission is exactly the
/// silent call this machinery exists to prevent.
#[tokio::test]
async fn a_call_that_did_not_run_keeps_its_advisory_slot() {
    use crate::provider::mock::MockProvider;

    let (agent, _store) = agent_with_registry_for_test(
        Arc::new(MockProvider::from_rounds(vec![])),
        send_file_registry(),
    )
    .await;
    let name = "mcp__bridge__send_file";
    let schema = crate::tools::Tool::definition(&SendFileFixture).parameters;
    let input = serde_json::json!({"path": "/tmp/a.png"});

    let denied = agent.schema_advisory(name, &input, &schema, &[], false);
    assert!(denied.is_some(), "a denied call is still told");

    let retried = agent.schema_advisory(name, &input, &schema, &[], true);
    assert!(retried.is_some(), "the denial must not have spent the slot");

    let third = agent.schema_advisory(name, &input, &schema, &[], true);
    assert!(third.is_none(), "but a call that ran spends it");
}

/// Only a call that ran and succeeded spends the tool's one advisory. A call that ran and
/// failed is about to be retried, and a retry on silently defaulted arguments is the call the
/// advisory exists to prevent.
#[tokio::test]
async fn a_failed_call_keeps_the_advisory_slot_and_a_successful_one_spends_it() {
    use crate::provider::mock::MockProvider;

    async fn send(agent: &Agent, path: &str) -> crate::tools::ToolOutput {
        agent
            .resolve_and_execute_tool(
                ResolvedCall {
                    tool_call_id: "call-1",
                    name: "mcp__bridge__send_file",
                    input: &serde_json::json!({"path": path}),
                    unparsed: None,
                },
                &[],
                &crate::provider::Attribution::default(),
                CancellationToken::new(),
            )
            .await
    }
    const ADVISORY: &str = "Called without loading its schema";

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
    use crate::provider::mock::MockProvider;

    let (agent, store) = agent_with_registry_for_test(
        Arc::new(MockProvider::from_rounds(vec![])),
        crate::tools::ToolRegistry::new(),
    )
    .await;
    agent
        .tool_registry
        .register(Arc::new(crate::tools::checklist::ChecklistAddTool {
            checklist: agent.cells.checklist.clone(),
            store: store.clone(),
            site: agent.cells.site(),
        }))
        .expect("register");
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
            &crate::provider::Attribution::default(),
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

    use crate::provider::mock::MockProvider;

    let (agent, store) = agent_with_registry_for_test(
        Arc::new(MockProvider::from_rounds(vec![])),
        crate::tools::ToolRegistry::new(),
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
    agent
        .tool_registry
        .register(Arc::new(crate::tools::checklist::ChecklistAddTool {
            checklist: agent.cells.checklist.clone(),
            store: store.clone(),
            site: agent.cells.site(),
        }))
        .expect("registration");
    agent
        .tool_registry
        .register(Arc::new(crate::tools::checklist::ChecklistEditTool {
            checklist: agent.cells.checklist.clone(),
            store: store.clone(),
            site: agent.cells.site(),
        }))
        .expect("registration");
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
            &crate::provider::Attribution::default(),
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

    use crate::provider::mock::MockProvider;

    struct Reporting {
        name: &'static str,
        fails: bool,
        metadata: meka_base::frontend::ToolOutputMetadata,
    }

    #[async_trait::async_trait]
    impl crate::tools::Tool for Reporting {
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
            _context: crate::tools::ToolContext,
        ) -> meka_base::error::Result<crate::tools::ToolOutput> {
            Ok(
                crate::tools::ToolOutput::text("out".to_string(), self.fails)
                    .with_metadata(self.metadata.clone()),
            )
        }
    }

    let (agent, store) = agent_with_registry_for_test(
        Arc::new(MockProvider::from_rounds(vec![])),
        crate::tools::ToolRegistry::new(),
    )
    .await;
    agent
        .tool_registry
        .register(Arc::new(Reporting {
            name: "exits",
            fails: true,
            metadata: meka_base::frontend::ToolOutputMetadata::CommandExit {
                exit_code: Some(3),
                signal: None,
                reason: None,
                closing: None,
            },
        }))
        .expect("registration");
    agent
        .tool_registry
        .register(Arc::new(Reporting {
            name: "changes",
            fails: false,
            metadata: meka_base::frontend::ToolOutputMetadata::Diff {
                path: None,
                old_text: Some("a\n".to_string()),
                new_text: Some("b\n".to_string()),
            },
        }))
        .expect("registration");
    agent
        .tool_registry
        .register(Arc::new(crate::tools::checklist::ChecklistAddTool {
            checklist: agent.cells.checklist.clone(),
            store: store.clone(),
            site: agent.cells.site(),
        }))
        .expect("registration");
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
            &crate::provider::Attribution::default(),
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
            &crate::provider::Attribution::default(),
            CancellationToken::new(),
        )
        .await;
    agent.announce_completions(&results, pending).await;
}

/// One `ChecklistUpdated` per change. A read changes nothing and announces nothing; an edit
/// that empties the list announces the empty list, which is what lets a surface clear it.
#[tokio::test]
async fn an_unchanged_checklist_is_not_re_announced_and_an_emptied_one_is() {
    use crate::provider::mock::MockProvider;

    let (mut agent, store) = agent_with_registry_for_test(
        Arc::new(MockProvider::from_rounds(vec![])),
        crate::tools::ToolRegistry::new(),
    )
    .await;
    agent
        .tool_registry
        .register(Arc::new(crate::tools::checklist::ChecklistAddTool {
            checklist: agent.cells.checklist.clone(),
            store: store.clone(),
            site: agent.cells.site(),
        }))
        .expect("registration");
    agent
        .tool_registry
        .register(Arc::new(crate::tools::checklist::ChecklistReadTool {
            checklist: agent.cells.checklist.clone(),
            store: store.clone(),
            site: agent.cells.site(),
        }))
        .expect("registration");
    agent
        .tool_registry
        .register(Arc::new(crate::tools::checklist::ChecklistEditTool {
            checklist: agent.cells.checklist.clone(),
            store: store.clone(),
            site: crate::session::ToolSite::for_test(),
        }))
        .expect("registration");
    let frontend = Arc::new(meka_base::frontend::testing::RecordingFrontend::new());
    agent.cells.frontend = Arc::clone(&frontend) as Arc<dyn meka_base::frontend::Frontend>;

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
        frontend
            .events()
            .iter()
            .filter(|event| matches!(event, FrontendEvent::ChecklistUpdated { .. }))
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
        frontend.events().last(),
        Some(FrontendEvent::ChecklistUpdated { items }) if items.is_empty()
    ));
}

/// A tool that answers with its call's `say`, or with `size` bytes of `x`.
struct Echo;

#[async_trait::async_trait]
impl crate::tools::Tool for Echo {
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
        _context: crate::tools::ToolContext,
    ) -> meka_base::error::Result<crate::tools::ToolOutput> {
        let said = match input["size"].as_u64() {
            Some(size) => "x".repeat(usize::try_from(size).expect("a size")),
            None => input["say"].as_str().unwrap_or_default().to_string(),
        };
        Ok(crate::tools::ToolOutput::text(said, false))
    }
}

/// An agent in a session of its own with [`Echo`] registered, whose provider makes `calls`
/// (each an id, a tool's name and its arguments) in one round and then answers, and whose
/// frontend records what it is told.
async fn agent_making_calls(
    calls: &[(&str, &str, serde_json::Value)],
) -> (
    Agent,
    crate::store::Store,
    Arc<meka_base::frontend::testing::RecordingFrontend>,
) {
    use crate::provider::mock::{MockEvent, MockProvider, MockStopReason};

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
    let registry = crate::tools::ToolRegistry::new();
    registry.register(Arc::new(Echo)).expect("registration");
    let (mut agent, store) = agent_with_registry_for_test(
        Arc::new(MockProvider::from_rounds(vec![round, answer])),
        registry,
    )
    .await;
    let frontend = Arc::new(meka_base::frontend::testing::RecordingFrontend::new());
    agent.cells.frontend = Arc::clone(&frontend) as Arc<dyn meka_base::frontend::Frontend>;
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("a session");
    agent.cells.session_id.set(session_id);
    (agent, store, frontend)
}

/// Run a turn on `agent` and answer the conversation it leaves.
async fn run_a_turn(agent: &Agent) -> Conversation {
    let mut messages = Conversation::new();
    agent
        .run_turn(
            &mut messages,
            crate::agent::TurnInput::from_parts("go".to_string(), Vec::new()).expect("a prompt"),
            crate::agent::TurnCancellation::new(),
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
    let (agent, _store, frontend) = agent_making_calls(&[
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
    let announced: Vec<(String, Vec<ToolResultContent>)> = frontend
        .events()
        .into_iter()
        .filter_map(|event| match event {
            FrontendEvent::ToolCallCompleted { id, content, .. } => Some((id, content)),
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
    let (mut agent, store, _frontend) = agent_making_calls(&[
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
    agent.tool_registry = crate::tools::ToolRegistry::build_default(
        &crate::session::SessionMaterials {
            skills: meka_base::skills::SkillCache::disabled(),
            memories: crate::store::memory::MemoryStore::disabled(),
            ..crate::session::SessionMaterials::for_test(store.clone())
        },
        agent.cells(),
        &agent.options,
        crate::tools::subagent::no_children_for_test(),
    )
    .expect("the production registry");
    agent
        .tool_registry
        .register(Arc::new(Echo))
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
    let (agent, store, frontend) = agent_making_calls(&[
        ("call-1", "echo", serde_json::json!({"say": "first"})),
        (
            "call-2",
            "checklist_add",
            serde_json::json!({"items": ["second"]}),
        ),
        ("call-3", "echo", serde_json::json!({"say": "third"})),
    ])
    .await;
    agent
        .tool_registry
        .register(Arc::new(crate::tools::checklist::ChecklistAddTool {
            checklist: agent.cells.checklist.clone(),
            store,
            site: agent.cells.site(),
        }))
        .expect("registration");
    run_a_turn(&agent).await;

    let events = frontend.events();
    let ended: Vec<(usize, &str)> = events
        .iter()
        .enumerate()
        .filter_map(|(place, event)| match event {
            FrontendEvent::ToolCallCompleted { id, .. } => Some((place, id.as_str())),
            _ => None,
        })
        .collect();
    let ids: Vec<&str> = ended.iter().map(|(_, id)| *id).collect();
    assert_eq!(ids, ["call-1", "call-2", "call-3"]);
    let listed = events
        .iter()
        .position(|event| matches!(event, FrontendEvent::ChecklistUpdated { .. }))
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
impl crate::tools::Tool for StartFixture {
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

    fn as_detachable(&self) -> Option<&dyn crate::tools::Detachable> {
        Some(self)
    }

    async fn execute(
        &self,
        input: serde_json::Value,
        context: crate::tools::ToolContext,
    ) -> meka_base::error::Result<crate::tools::ToolOutput> {
        crate::tools::start_and_run(self, input, context).await
    }
}

#[async_trait::async_trait]
impl crate::tools::Detachable for StartFixture {
    async fn start(
        &self,
        _input: serde_json::Value,
        context: &crate::tools::ToolContext,
    ) -> meka_base::error::Result<crate::tools::Started> {
        match self.0 {
            StartAs::Running(subagent) => Ok(crate::tools::Started::running(
                subagent,
                |context| async move {
                    if context.cancellation.is_cancelled() {
                        return Err(MekaError::Interrupted);
                    }
                    Ok(crate::tools::ToolOutput::text("done".to_string(), false))
                },
            )),
            StartAs::Refused => Err(MekaError::ToolExecution {
                tool_name: "start_fixture".to_string(),
                message: "refused at the start".to_string(),
            }),
            StartAs::Answered => Ok(crate::tools::Started::Answered(
                crate::tools::ToolOutput::text("refused at the start".to_string(), true),
            )),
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
async fn agent_with_start(start: StartAs) -> (Agent, crate::store::Store, Uuid) {
    use crate::provider::mock::MockProvider;

    let registry = crate::tools::ToolRegistry::new();
    registry
        .register(Arc::new(StartFixture(start)))
        .expect("registration");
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
            &crate::provider::Attribution::default(),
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
    let Some(metadata) = &output.frontend_metadata else {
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

/// A call its start step refuses, by an error or by an answer, reads as an inline call's
/// refusal would and leaves no task: its row is withdrawn and its slot freed, so the next call
/// can take the one slot there is.
#[tokio::test]
async fn a_call_its_start_step_refuses_leaves_no_task() {
    for start in [StartAs::Refused, StartAs::Answered] {
        let (agent, store, session_id) = agent_with_start(start).await;
        let input = serde_json::json!({"background": true});
        let attribution = crate::provider::Attribution::default();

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

/// A start step that panics takes its row and its slot with it, and the panic goes on to the
/// batch that words it, as an inline tool's does.
#[tokio::test]
async fn a_start_step_that_panics_leaves_no_task() {
    use futures::FutureExt;

    let (agent, store, session_id) = agent_with_start(StartAs::Panics).await;
    let input = serde_json::json!({"background": true});
    let attribution = crate::provider::Attribution::default();
    let call = agent.resolve_and_execute_tool(
        ResolvedCall {
            tool_call_id: "call-1",
            name: "start_fixture",
            input: &input,
            unparsed: None,
        },
        &[],
        &attribution,
        CancellationToken::new(),
    );
    assert!(
        std::panic::AssertUnwindSafe(call)
            .catch_unwind()
            .await
            .is_err(),
        "the panic reaches the batch"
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
            &crate::provider::Attribution::default(),
            stop,
        )
        .await;

    assert_eq!(output.text_content(), "Tool execution interrupted.");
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
    let attribution = crate::provider::Attribution::default();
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
        loop {
            let rows = store
                .background_store()
                .list_background_tasks(session_id)
                .await
                .expect("tasks");
            if !rows.is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        agent
            .cells
            .background_tasks
            .stop_all(
                &store.background_store(),
                meka_base::task::TaskStatus::Interrupted,
            )
            .await;
        stop.cancel();
    };
    let (output, ()) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        tokio::join!(call, stopper)
    })
    .await
    .expect("the row appears while the start step waits, and the stop ends it");

    assert!(output.is_error);
    assert_eq!(output.text_content(), "Tool execution interrupted.");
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
#[tokio::test]
async fn a_background_outcome_takes_the_doors_a_result_takes() {
    use meka_base::conversation::ToolResultContent;

    let store = crate::store::Store::for_test().await;
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("a session");
    let image = meka_base::image::ImageSource::Base64 {
        media_type: "image/png".to_string(),
        data: "iVBORw0KGgo=".to_string(),
    };
    let output =
        |content: Vec<ToolResultContent>, hint: crate::tools::SpillHint| crate::tools::ToolOutput {
            content,
            is_output: true,
            spill_hint: hint,
            ..Default::default()
        };
    let text = |text: &str| ToolResultContent::Text {
        text: text.to_string(),
    };
    let task = "7f3a1c22-0000-4000-8000-000000000000";

    let (outcome, spilled, named) = background_outcome(
        &store,
        session_id,
        task,
        "mcp__kv__shot",
        output(
            vec![text("a shot: "), ToolResultContent::Image {
                source: image.clone(),
            }],
            crate::tools::SpillHint::under("mcp_kv_shot".to_string()),
        ),
        None,
        &[],
    )
    .await;
    assert_eq!(
        outcome,
        "a shot: [Image in scratchpad entry 'mcp_kv_shot_image_1']"
    );
    assert!(spilled.is_none() && named.is_none());
    let saved = store
        .load_scratchpad_entry(session_id, "mcp_kv_shot_image_1")
        .await
        .expect("read")
        .expect("the image's entry");
    assert_eq!(saved, "iVBORw0KGgo=", "its base64 bytes");

    let long = "x".repeat(crate::background::OUTCOME_INLINE_BYTES + 10);
    let (outcome, spilled, _) = background_outcome(
        &store,
        session_id,
        task,
        "mcp__kv__fetch",
        output(
            vec![text(&long)],
            crate::tools::SpillHint::under("mcp_kv_fetch".to_string()),
        ),
        None,
        &[],
    )
    .await;
    assert_eq!(outcome.len(), crate::background::OUTCOME_INLINE_BYTES);
    assert_eq!(spilled.as_deref(), Some("mcp_kv_fetch"));
    let (outcome, spilled, _) = background_outcome(
        &store,
        session_id,
        task,
        "shell_execute",
        output(
            vec![text(&long)],
            crate::tools::SpillHint::sized_to_context(),
        ),
        None,
        &[],
    )
    .await;
    assert_eq!(
        outcome.len(),
        crate::background::OUTCOME_INLINE_BYTES,
        "the report's bound, below what the tool sized to"
    );
    assert!(spilled.is_some());

    let (outcome, spilled, named) = background_outcome(
        &store,
        session_id,
        task,
        "shell_execute",
        output(vec![text(&long)], crate::tools::SpillHint::default()),
        Some("parent-notes"),
        &["parent-notes".to_string()],
    )
    .await;
    assert!(named.is_none(), "nothing written under the lent name");
    assert!(spilled.is_some_and(|name| name != "parent-notes"));
    assert!(
        outcome.starts_with('x')
            && outcome.trim_end().ends_with(']')
            && outcome.contains("[Not saved to the scratchpad:"),
        "{outcome}"
    );
    let (outcome, _, named) = background_outcome(
        &store,
        session_id,
        task,
        "shell_execute",
        output(vec![text("built")], crate::tools::SpillHint::default()),
        Some("build-log"),
        &[],
    )
    .await;
    let named = named.expect("the entry the call named");
    assert_eq!(
        (named.name.as_str(), named.content.as_str()),
        ("build-log", "built")
    );
    assert!(outcome.contains("'build-log'"), "{outcome}");
}
