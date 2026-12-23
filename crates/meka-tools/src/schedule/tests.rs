use tokio_util::sync::CancellationToken;

use super::*;

async fn harness() -> (ScheduleCreateTool, crate::session::SharedSessionId, Store) {
    let manager = Store::for_test().await;
    let session = manager
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create session");
    let session_id = crate::session::SharedSessionId::new(Some(session));
    let tool = ScheduleCreateTool {
        store: manager.clone(),
        config: ResolvedScheduleConfig::default(),
        // Gone at once: only a gate on a tool asks it, and a test of one hands the tool its own.
        registry: crate::ToolRegistry::new().handle(),
        gate_tools: None,
        site: crate::session::ToolSite::for_test()
            .with_permission(meka_base::permission::SharedPermission::new(
                Permission::Unrestricted,
                meka_base::permission::EnabledPermissions::ALL,
            ))
            .with_session_id(session_id.clone()),
    };
    (tool, session_id, manager)
}

/// The tool the process below reaches on a connected server.
const ORDER: &str = "mcp__shop__get_order";

/// A process whose one gate tool is [`ORDER`], whatever a session of it holds.
#[derive(Debug)]
struct ShopTools;

#[async_trait]
impl GateTools for ShopTools {
    fn resolve(&self, name: &str) -> Option<Permission> {
        (name == ORDER).then_some(Permission::Read)
    }

    async fn call(
        &self,
        _name: &str,
        _arguments: &serde_json::Value,
        _timeout: std::time::Duration,
        _cwd: Option<&std::path::Path>,
        _session_id: Option<Uuid>,
    ) -> std::result::Result<meka_base::schedule::ProbeOutcome, String> {
        Err("no gate runs as it is created".to_string())
    }
}

/// A gate names a tool the session has: deferred and not loaded, declared outright, or one whose
/// name its wire rejects, since a gate does not go through the wire. One withheld from the session
/// is refused as a name no tool has is, ahead of an approval as when it runs, and leaves no row.
#[tokio::test]
async fn a_gate_names_only_a_tool_the_session_has() {
    use crate::{ToolRegistry, ToolScope};
    let with_order = |registry: ToolRegistry| {
        registry.register_deferred_fixture(ORDER);
        registry
    };
    let withholding = with_order(ToolRegistry::new());
    let deferring = with_order(ToolRegistry::new());
    deferring.register_load_tool_for_test();
    let declaring = with_order(ToolRegistry::new_with_filter_and_scope(
        meka_base::config::BuiltinToolFilter::default(),
        ToolScope::default().allowing(None::<Vec<String>>, Some([ORDER.to_string()])),
    ));
    let rejected = with_order(ToolRegistry::new());
    rejected.publish_profile_for_test(&crate::subagent::testing::binding_on(Arc::new(
        meka_provider::mock::MockProvider::from_rounds(Vec::new()).rejecting(ORDER),
    )));
    assert!(
        matches!(withholding.find(ORDER), crate::Found::Nothing)
            && matches!(deferring.find(ORDER), crate::Found::Deferred(_))
            && matches!(declaring.find(ORDER), crate::Found::Active(_))
            && matches!(rejected.find(ORDER), crate::Found::Rejected),
        "the premise: what each session has of the tool"
    );

    let (mut tool, session_id, store) = harness().await;
    tool.gate_tools = Some(Arc::new(ShopTools));
    let input = |name: &str| serde_json::json!({"prompt": "x", "every": "1h", "gate": {"check": {"tool": name}}});
    let context = || crate::ToolContext::for_test(CancellationToken::new());
    let absent = "mcp__shop__no_such_tool";

    tool.registry = withholding.handle();
    let mut refusals = Vec::new();
    for name in [ORDER, absent] {
        let ahead = tool
            .refusal_at_level(Permission::Read, &input(name))
            .await
            .unwrap_or_else(|| panic!("{name} is refused ahead of an approval"))
            .text_content();
        let run = tool
            .execute(input(name), context())
            .await
            .expect_err("refused as it runs");
        assert_eq!(ahead, ToolOutput::from_error(&run).text_content());
        refusals.push(ahead);
    }
    assert_eq!(refusals[0].replace(ORDER, absent), refusals[1]);
    let session = session_id.get().expect("the session");
    let rows = || async {
        let listed = store.schedule_store().list_schedules(session).await;
        listed.expect("listed").len()
    };
    assert_eq!(rows().await, 0, "a refused gate leaves no row");

    for (having, registry) in [
        ("deferred", &deferring),
        ("declared", &declaring),
        ("rejected by its wire", &rejected),
    ] {
        tool.registry = registry.handle();
        assert!(
            tool.refusal_at_level(Permission::Read, &input(ORDER))
                .await
                .is_none(),
            "{having}"
        );
        tool.execute(input(ORDER), context())
            .await
            .unwrap_or_else(|error| panic!("{having}: {error}"));
    }
    assert_eq!(rows().await, 3);
}

/// A deferred tool the session holds is a gate's only at a level where the session can load it:
/// with `[tools.tool_permissions]` putting `tool_load` above `read`, a gate on one set at `read` is
/// refused as a name no tool has is, and one set at a level that admits the load is taken, with
/// nothing loaded. The approvals switch changes neither, since nobody is asked when a gate runs.
#[tokio::test]
async fn a_gate_names_no_deferred_tool_the_session_loads_only_above_its_level() {
    use crate::ToolRegistry;
    let registry =
        ToolRegistry::new_with_filter(meka_base::config::BuiltinToolFilter::from_config(
            None,
            Vec::new(),
            std::collections::HashMap::from([("tool_load".to_string(), Permission::Unrestricted)]),
        ));
    registry.register_load_tool_for_test();
    registry.register_deferred_fixture(ORDER);
    assert!(
        matches!(registry.find(ORDER), crate::Found::Deferred(_)),
        "the premise: deferred to the session at any level"
    );
    let (mut tool, session_id, store) = harness().await;
    tool.registry = registry.handle();
    tool.gate_tools = Some(Arc::new(ShopTools));
    let input = |name: &str| serde_json::json!({"prompt": "x", "every": "1h", "gate": {"check": {"tool": name}}});
    let absent = "mcp__shop__no_such_tool";

    for (level, approvals, is_taken) in [
        (Permission::Read, false, false),
        (Permission::Read, true, false),
        (Permission::Workspace, false, true),
        (Permission::Workspace, true, true),
    ] {
        tool.site.permission = meka_base::permission::SharedPermission::new(
            level,
            meka_base::permission::EnabledPermissions::ALL,
        )
        .with_approvals(approvals);
        let mut ahead = Vec::new();
        let mut run = Vec::new();
        for name in [ORDER, absent] {
            let said = tool.refusal_at_level(level, &input(name)).await;
            ahead.push(said.map(|refusal| refusal.text_content().replace(name, "<name>")));
            let context = crate::ToolContext::for_test(CancellationToken::new());
            let said = tool.execute(input(name), context).await.err();
            run.push(said.map(|refusal| {
                let refusal = ToolOutput::from_error(&refusal);
                refusal.text_content().replace(name, "<name>")
            }));
        }
        assert_eq!(ahead, run, "{level}");
        let [on_the_tool, on_no_tool] = ahead.as_slice() else {
            panic!("two gates: {ahead:?}");
        };
        assert!(on_no_tool.is_some(), "{level}");
        if is_taken {
            assert_eq!(*on_the_tool, None, "{level}");
        } else {
            assert_eq!(on_the_tool, on_no_tool, "{level}");
        }
    }
    let session = session_id.get().expect("the session");
    let planted = store.schedule_store().list_schedules(session).await;
    assert_eq!(planted.expect("listed").len(), 2);
}

#[tokio::test]
async fn create_reports_the_resolved_fire_time() {
    let (tool, _session_id, _manager) = harness().await;
    let output = tool
        .execute(
            serde_json::json!({"prompt": "check the deploy", "at": "20m"}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("creates");
    let text = output.text_content();
    assert!(text.contains("Next fire:"), "{text}");
    // The relative half is the part that catches a timing meaning something other than
    // intended, so it must actually be present.
    assert!(text.contains("in 19m"), "{text}");
}

#[tokio::test]
async fn create_requires_exactly_one_timing() {
    let (tool, _session_id, _manager) = harness().await;
    let none = tool
        .execute(
            serde_json::json!({"prompt": "x"}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect_err("no timing is an error");
    assert!(none.to_string().contains("one of"), "{none}");

    let both = tool
        .execute(
            serde_json::json!({"prompt": "x", "at": "20m", "every": "1h"}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect_err("two timings is an error");
    assert!(both.to_string().contains("exactly one"), "{both}");
}

/// The permission rules that cannot live in `required_permission`, since that is per-tool: a gate
/// below `unrestricted`, and every schedule at `none`, where no tool runs.
#[tokio::test]
async fn a_gate_is_refused_below_write_and_the_reminder_only_where_no_tool_runs() {
    // Every level below `unrestricted` that runs tools, not just `read`. `workspace` is the one
    // that matters: letting it pass this door is a one-call escape, since `schedule_create` with a
    // gate runs arbitrary unconfined commands from inside the confined level within one poll
    // interval.
    for level in [Permission::Read, Permission::Workspace] {
        refuses_a_gate_at(level).await;
    }

    // At `none` no fire of either could run: both are refused for the level, as the runtime's door
    // refuses them, and nothing is written.
    let (mut tool, session_id, manager) = harness().await;
    tool.site.permission = meka_base::permission::SharedPermission::new(
        Permission::None,
        meka_base::permission::EnabledPermissions::ALL,
    );
    for input in [
        serde_json::json!({
            "prompt": "x",
            "every": "1h",
            "gate": {"check": {"command": "true"}}
        }),
        serde_json::json!({"prompt": "x", "every": "1h"}),
    ] {
        let refused = tool
            .execute(
                input,
                crate::ToolContext::for_test(CancellationToken::new()),
            )
            .await
            .expect_err("nothing fires at none");
        assert!(
            refused
                .to_string()
                .contains("this session is at `none`, where no tool runs"),
            "{refused}"
        );
    }
    let session = session_id.get().expect("the session");
    assert!(
        manager
            .schedule_store()
            .list_schedules(session)
            .await
            .expect("listed")
            .is_empty(),
        "no row is written"
    );
}

/// What the level decides is said ahead of an approval, in the words `execute` uses: at `none` a
/// schedule is refused for the level, gated or not, at `read` an ungated one meets nothing, and a
/// gate the level does not let run is refused at it.
#[tokio::test]
async fn the_refusal_a_level_decides_is_said_ahead_of_an_approval() {
    let (mut tool, _session_id, _manager) = harness().await;
    let reminder = serde_json::json!({"prompt": "x", "every": "1h"});
    let gated = serde_json::json!({
        "prompt": "x",
        "every": "1h",
        "gate": {"check": {"command": "true"}}
    });

    let said = tool
        .refusal_at_level(Permission::None, &reminder)
        .await
        .expect("refused at none");
    assert!(said.is_error);
    tool.site.permission = meka_base::permission::SharedPermission::new(
        Permission::None,
        meka_base::permission::EnabledPermissions::ALL,
    );
    let executed = tool
        .execute(
            reminder.clone(),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect_err("refused at none");
    assert_eq!(
        said.text_content(),
        ToolOutput::from_error(&executed).text_content()
    );
    let gated_at_none = tool
        .refusal_at_level(Permission::None, &gated)
        .await
        .expect("refused at none");
    assert_eq!(gated_at_none.text_content(), said.text_content());

    assert!(
        tool.refusal_at_level(Permission::Read, &reminder)
            .await
            .is_none()
    );
    let gate_refused = tool
        .refusal_at_level(Permission::Workspace, &gated)
        .await
        .expect("a shell gate needs `unrestricted`");
    assert!(
        gate_refused.text_content().contains("`unrestricted`"),
        "{}",
        gate_refused.text_content()
    );
}

async fn refuses_a_gate_at(level: Permission) {
    let (mut tool, _session_id, _manager) = harness().await;
    tool.site.permission = meka_base::permission::SharedPermission::new(
        level,
        meka_base::permission::EnabledPermissions::ALL,
    );

    let refused = tool
        .execute(
            serde_json::json!({
                "prompt": "x",
                "every": "1h",
                "gate": {"check": {"command": "true"}}
            }),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect_err("a gate needs an unattended-write level");
    assert!(
        refused.to_string().contains("`unrestricted`"),
        "the refusal at {level} must name the level a gate needs: {refused}"
    );

    // The same schedule without a gate is fine at read: scheduling a prompt grants nothing,
    // since the turn it produces is permission-checked when it runs.
    tool.execute(
        serde_json::json!({"prompt": "x", "every": "1h"}),
        crate::ToolContext::for_test(CancellationToken::new()),
    )
    .await
    .unwrap_or_else(|error| panic!("an ungated reminder is allowed at {level}: {error}"));
}

/// A gate spelled as a JSON string is refused naming `gate`, not read as one with no `check`.
#[tokio::test]
async fn a_gate_that_is_not_an_object_is_refused_by_name() {
    let (tool, _session_id, _manager) = harness().await;
    let refused = tool
        .execute(
            serde_json::json!({
                "prompt": "x",
                "every": "1h",
                "gate": "{\"check\": {\"command\": \"true\"}}"
            }),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect_err("a string is not a gate");
    assert!(
        refused.to_string().contains("'gate' must be an object"),
        "{refused}"
    );
}

#[tokio::test]
async fn create_enforces_the_schedule_ceiling() {
    let (mut tool, _session_id, _manager) = harness().await;
    tool.config = ResolvedScheduleConfig {
        max_schedules: 1,
        ..ResolvedScheduleConfig::default()
    };
    tool.execute(
        serde_json::json!({"prompt": "first", "every": "1h"}),
        crate::ToolContext::for_test(CancellationToken::new()),
    )
    .await
    .expect("first fits");
    let error = tool
        .execute(
            serde_json::json!({"prompt": "second", "every": "1h"}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect_err("second exceeds the ceiling");
    assert!(error.to_string().contains("limit"), "{error}");
}

#[tokio::test]
async fn create_rejects_a_one_shot_in_the_past() {
    let (tool, _session_id, _manager) = harness().await;
    let error = tool
        .execute(
            serde_json::json!({"prompt": "x", "at": "2020-01-01T00:00:00Z"}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect_err("a past instant has no next occurrence");
    assert!(error.to_string().contains("future"), "{error}");
}

/// The model can read back the arguments it wrote into a tool gate.
///
/// `schedule_list` is the only surface that shows them: the HTTP view and `meka schedule list`
/// are read by parties who did not author the schedule, and arguments are where a pasted
/// credential would sit. Without this the model could not tell a gate it built with the wrong
/// `folder` from a correct one.
#[tokio::test]
async fn list_shows_a_tool_gate_s_arguments_to_the_model_that_wrote_them() {
    let (_tool, session_id, manager) = harness().await;
    // Planted through the store rather than `schedule_create`: the creation door needs a live
    // tool dispatcher to authorize a tool gate, and what is under test here is the rendering.
    let id = session_id.get().expect("harness made a session");
    let timing = Timing::parse_every("1h").expect("parses");
    let now = Utc::now();
    manager
        .schedule_store()
        .create_schedule(
            &Schedule {
                attempts: 0,
                id: uuid::Uuid::new_v4().to_string(),
                session_id: id,
                timing: timing.clone(),
                prompt: "watch it".to_string(),
                gate: Some(Gate {
                    probe: GateProbe::Tool {
                        name: "mcp__bridge__unseen".to_string(),
                        arguments: serde_json::json!({"folder": "sentinel-9c3f"}),
                    },
                    predicate: GatePredicate::Succeeded,
                    last_output: None,
                    permission: Permission::Read,
                }),
                created_at: now,
                last_fired_at: None,
                next_fire_at: timing.next_after(now).expect("has a next fire"),
            },
            usize::MAX,
        )
        .await
        .expect("plants the schedule");

    let list = ScheduleListTool {
        context: ScheduleContext {
            store: manager.clone(),
            site: crate::session::ToolSite::for_test()
                .with_session_id(session_id.clone())
                .with_permission(meka_base::permission::SharedPermission::new(
                    Permission::Unrestricted,
                    meka_base::permission::EnabledPermissions::DEFAULT,
                )),
        },
        gate_tools: None,
    };
    let listed = list
        .execute(
            serde_json::json!({}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("lists")
        .text_content();
    assert!(listed.contains("mcp__bridge__unseen"), "{listed}");
    assert!(
        listed.contains("sentinel-9c3f"),
        "the arguments the model wrote must come back to it: {listed}"
    );
}

/// `schedule_list` is where the model looks when it wants detail, so it is where the reason a
/// schedule is dead belongs. Showing the gate's *definition* and stopping there reads as
/// healthy however long the gate has been refused.
#[tokio::test]
async fn list_reports_a_gate_that_cannot_currently_fire() {
    let (tool, session_id, manager) = harness().await;
    tool.execute(
        serde_json::json!({
            "prompt": "watch the build",
            "every": "1h",
            "gate": {"check": {"command": "gh pr checks"}, "when": "changed"}
        }),
        crate::ToolContext::for_test(CancellationToken::new()),
    )
    .await
    .expect("creates at unrestricted");

    // What the operator did afterwards: dropped the session to `read`.
    let list = ScheduleListTool {
        context: ScheduleContext {
            store: manager.clone(),
            site: crate::session::ToolSite::for_test()
                .with_session_id(session_id.clone())
                .with_permission(meka_base::permission::SharedPermission::new(
                    Permission::Read,
                    meka_base::permission::EnabledPermissions::DEFAULT,
                )),
        },
        gate_tools: None,
    };
    let listed = list
        .execute(
            serde_json::json!({}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("lists")
        .text_content();
    assert!(
        listed.contains("NOT FIRING"),
        "a withheld gate must say so: {listed}"
    );
    assert!(
        listed.contains("unrestricted"),
        "and name what it needs: {listed}"
    );
}

#[tokio::test]
async fn list_and_cancel_round_trip() {
    let (tool, session_id, manager) = harness().await;
    tool.execute(
        serde_json::json!({"prompt": "watch the build", "every": "1h"}),
        crate::ToolContext::for_test(CancellationToken::new()),
    )
    .await
    .expect("creates");

    let list = ScheduleListTool {
        context: ScheduleContext {
            store: manager.clone(),
            site: crate::session::ToolSite::for_test()
                .with_session_id(session_id.clone())
                .with_permission(meka_base::permission::SharedPermission::new(
                    Permission::Unrestricted,
                    meka_base::permission::EnabledPermissions::DEFAULT,
                )),
        },
        gate_tools: None,
    };
    let listed = list
        .execute(
            serde_json::json!({}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("lists")
        .text_content();
    assert!(listed.contains("watch the build"), "{listed}");

    let short = listed
        .split_whitespace()
        .next()
        .expect("id is the first token")
        .to_string();
    let cancel = ScheduleCancelTool {
        schedules: Arc::new(StoreSchedules::new(manager.clone())),
        context: ScheduleContext {
            store: manager,
            site: crate::session::ToolSite::for_test().with_session_id(session_id),
        },
    };
    let canceled = cancel
        .execute(
            serde_json::json!({"id": short}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("cancels")
        .text_content();
    assert!(canceled.contains("Canceled schedule"), "{canceled}");

    let after = list
        .execute(
            serde_json::json!({}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("lists")
        .text_content();
    assert!(after.contains("No schedules"), "{after}");
}

/// The store keeps a schedule whose stored id does not decode cancelable by its column, and the
/// cancel of one answers that it was canceled, whatever characters its id holds where the short
/// form cuts it.
#[tokio::test]
async fn canceling_a_schedule_whose_stored_id_is_damaged_answers_that_it_was_canceled() {
    let (tool, session_id, manager) = harness().await;
    tool.execute(
        serde_json::json!({"prompt": "watch the build", "every": "1h"}),
        crate::ToolContext::for_test(CancellationToken::new()),
    )
    .await
    .expect("creates");
    manager
        .run_sql_for_test("UPDATE schedules SET id = 'abcdef0\u{e9}-damaged'")
        .await;
    let cancel = ScheduleCancelTool {
        schedules: Arc::new(StoreSchedules::new(manager.clone())),
        context: ScheduleContext {
            store: manager,
            site: crate::session::ToolSite::for_test().with_session_id(session_id),
        },
    };
    let canceled = cancel
        .execute(
            serde_json::json!({"id": "abcdef0"}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("cancels")
        .text_content();
    assert!(canceled.contains("Canceled schedule"), "{canceled}");
}

#[tokio::test]
async fn cancel_reports_a_miss_rather_than_failing() {
    let (_tool, session_id, manager) = harness().await;
    let cancel = ScheduleCancelTool {
        schedules: Arc::new(StoreSchedules::new(manager.clone())),
        context: ScheduleContext {
            store: manager,
            site: crate::session::ToolSite::for_test().with_session_id(session_id),
        },
    };
    let text = cancel
        .execute(
            serde_json::json!({"id": "deadbeef"}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("a miss is not an error")
        .text_content();
    assert!(text.contains("No schedule matching"), "{text}");
}

/// Canceling a schedule whose fire still waits tells the caller's `Events` the item was taken back,
/// so a host that announced the fire can say what became of it.
#[tokio::test]
async fn cancel_announces_the_waiting_fire_it_withdraws() {
    let (_tool, session_id, manager) = harness().await;
    let now = Utc::now();
    let timing = Timing::parse_every("1h").expect("parses");
    let next_fire_at = timing.next_after(now).expect("has a next fire");
    let schedule = Schedule {
        attempts: 0,
        id: Uuid::new_v4().to_string(),
        session_id: session_id.get().expect("the session"),
        timing,
        prompt: "check the deploy".to_string(),
        gate: None,
        created_at: now,
        last_fired_at: None,
        next_fire_at,
    };
    let schedules = manager.schedule_store();
    schedules
        .create_schedule(&schedule, usize::MAX)
        .await
        .expect("create schedule");
    assert!(
        schedules
            .claim_occurrence(
                &schedule.id,
                next_fire_at,
                "test",
                now,
                now + chrono::Duration::hours(1)
            )
            .await
            .expect("claim"),
        "the occurrence is takeable"
    );
    let meka_store::schedule::ClaimClosed::Yes(waiting) = schedules
        .queue_fire(
            &schedule,
            "test",
            Some(next_fire_at + chrono::Duration::hours(1)),
            None,
            meka_base::inbox::Fire {
                schedule_id: schedule.id.clone(),
                gate_output: None,
                occurrences: 1,
                due_at: next_fire_at,
                fired_at: now,
            },
        )
        .await
        .expect("queue the fire")
    else {
        panic!("the fire is queued");
    };

    let recorder = Arc::new(meka_base::ports::testing::Recorder::new());
    let cancel = ScheduleCancelTool {
        schedules: Arc::new(StoreSchedules::new(manager.clone())),
        context: ScheduleContext {
            store: manager,
            site: crate::session::ToolSite::for_test().with_session_id(session_id),
        },
    };
    let text = cancel
        .execute(serde_json::json!({"id": schedule.id}), crate::ToolContext {
            events: recorder.clone(),
            ..crate::ToolContext::for_test(CancellationToken::new())
        })
        .await
        .expect("cancels")
        .text_content();
    assert!(text.contains("Canceled schedule"), "{text}");
    let withdrawn: Vec<Uuid> = recorder
        .events()
        .into_iter()
        .filter_map(|event| match event {
            meka_base::ports::EngineEvent::InboxWithdrawn { item_id } => Some(item_id),
            _ => None,
        })
        .collect();
    assert_eq!(withdrawn, [waiting.item_id]);
}
