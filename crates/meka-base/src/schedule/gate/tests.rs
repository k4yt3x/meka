use super::*;
use crate::schedule::testing::{FixedTools, StillConnecting, tool_probe};

/// A gate request reads its strings as every tool argument is read: a blank field a model
/// filled in because it was shown is not given, and a value of the wrong type is refused by
/// name rather than read as the default.
#[test]
fn a_gate_request_reads_a_blank_field_as_not_given() {
    let check = serde_json::json!({"command": "gh pr list", "tool": "", "arguments": {}});
    assert!(matches!(
        GateProbe::parse_request(Some(&check)),
        Ok(GateProbe::Shell { command }) if command == "gh pr list"
    ));
    assert!(matches!(
        GatePredicate::parse_request(Some(&serde_json::json!(""))),
        Ok(GatePredicate::Changed)
    ));
    assert!(matches!(
        GatePredicate::parse_request(Some(&serde_json::json!({"matches": "", "at": "/x", "is": ""}))),
        Ok(GatePredicate::At { pointer, is: PointerTest::NotEmpty }) if pointer == "/x"
    ));
    let refused = GatePredicate::parse_request(Some(&serde_json::json!({"at": "/x", "is": 5})))
        .expect_err("a number is not a test");
    assert!(refused.contains("`when.is`"), "{refused}");
}

/// A pointer test has one spelling, the one `when.is` takes, a stored gate holds and a
/// listing says; a word that is none of them is refused naming them.
#[test]
fn a_pointer_test_has_its_one_spelling() {
    crate::text::assert_one_spelling(
        &PointerTest::ALL,
        &["not_empty", "empty", "changed"],
        "present",
        "not_empty, empty, changed",
    );
    for test in PointerTest::ALL {
        let parsed =
            GatePredicate::parse_request(Some(&serde_json::json!({"at": "/x", "is": test.name()})))
                .expect("a test by its name");
        assert_eq!(parsed.summary(), format!("/x {}", test.name()));
    }
    let refused =
        GatePredicate::parse_request(Some(&serde_json::json!({"at": "/x", "is": "present"})))
            .expect_err("not a test");
    assert!(
        refused.contains("`when.is`") && refused.contains("not_empty, empty, changed"),
        "{refused}"
    );
}

/// Every shape survives the round trip through the two columns, including the arguments a tool
/// probe carries. A gate that stored but did not reload would fire on whatever the decode
/// happened to produce.
#[test]
fn every_gate_shape_round_trips_through_its_columns() {
    let shapes = [
        (
            GateProbe::Shell {
                command: "gh pr checks".to_string(),
            },
            GatePredicate::Changed,
        ),
        (
            GateProbe::Shell {
                command: "curl -f https://example.test".to_string(),
            },
            GatePredicate::Succeeded,
        ),
        (
            GateProbe::Tool {
                name: "mcp__bridge__unseen".to_string(),
                arguments: serde_json::json!({"folder": "inbox"}),
            },
            GatePredicate::At {
                pointer: "/chats".to_string(),
                is: PointerTest::NotEmpty,
            },
        ),
        (
            GateProbe::Tool {
                name: "web_fetch".to_string(),
                arguments: serde_json::json!({"url": "https://example.test/health"}),
            },
            GatePredicate::Matches {
                pattern: "ok".to_string(),
            },
        ),
    ];

    for (probe, predicate) in shapes {
        let gate = Gate {
            probe: probe.clone(),
            predicate: predicate.clone(),
            last_output: Some("baseline".to_string()),
            permission: crate::permission::Permission::Read,
        };
        let restored = Gate::from_stored(
            probe.kind_str(),
            &gate.spec(),
            gate.last_output.clone(),
            gate.permission,
        )
        .expect("a gate Meka wrote must be one Meka can read");
        assert_eq!(restored.probe, probe);
        assert_eq!(restored.predicate, predicate);
        assert_eq!(restored.last_output.as_deref(), Some("baseline"));
    }
}

/// The three request-parser refusals, each of which would otherwise resolve silently or fail
/// late.
#[test]
fn the_request_parsers_refuse_what_they_cannot_answer() {
    // Naming both halves of a `when` is an ambiguity, not a precedence question: resolving it
    // to `matches` would give the model a gate watching something it did not ask for.
    let both = serde_json::json!({"matches": "x", "at": "/y", "is": "changed"});
    let error = GatePredicate::parse_request(Some(&both))
        .expect_err("`when` naming both is refused, as `check` naming both is");
    assert!(error.contains("both"), "{error}");

    // `arguments` reaches a tool, so it has to be the shape the tool schema declares.
    let scalar = serde_json::json!({"tool": "t", "arguments": "oops"});
    let error =
        GateProbe::parse_request(Some(&scalar)).expect_err("a string is not an argument object");
    assert!(error.contains("`check.arguments`"), "{error}");

    // The shapes that are fine stay fine, so the guards above are not just refusing everything.
    assert!(GatePredicate::parse_request(Some(&serde_json::json!({"matches": "x"}))).is_ok());
    assert!(
        GateProbe::parse_request(Some(&serde_json::json!({"tool": "t"})))
            .is_ok_and(|probe| matches!(probe, GateProbe::Tool { .. }))
    );
}

/// A schedule carrying `gate` and nothing else of interest, for the predicate tests that never
/// touch a store. A fresh id every call, so the process-global ledgers keyed by schedule id
/// cannot carry one test's state into another's.
fn schedule_carrying(gate: Option<Gate>) -> Schedule {
    Schedule {
        attempts: 0,
        id: uuid::Uuid::new_v4().to_string(),
        session_id: uuid::Uuid::nil(),
        timing: Timing::parse_every("1h").expect("parses"),
        prompt: "watch the thing".to_string(),
        gate,
        created_at: Utc::now(),
        last_fired_at: None,
        next_fire_at: Utc::now(),
    }
}

/// A gate whose server has not finished connecting is not reported as dead.
///
/// Between process start and `Connected`, and again on every reconnect, the tool is absent from
/// the snapshot. Marking that in the model's `[Scheduled]` block says a healthy schedule is
/// dead and then announces it alive a turn later, churn the model may act on. Authority is
/// unchanged: the fire door still declines, because the probe genuinely cannot run.
#[test]
fn a_gate_whose_server_is_still_connecting_is_not_reported_as_dead() {
    let gate = Gate {
        probe: tool_probe(),
        predicate: GatePredicate::Succeeded,
        last_output: None,
        permission: crate::permission::Permission::Read,
    };
    let level = crate::permission::Permission::Read;

    let schedule = schedule_carrying(Some(gate.clone()));

    assert_eq!(
        schedule_withheld_reason(
            &SchedulerMemory::default(),
            &schedule,
            level,
            Some(&StillConnecting)
        ),
        None,
        "a handshake in progress is not a verdict"
    );
    assert!(
        schedule_withheld_reason(
            &SchedulerMemory::default(),
            &schedule,
            level,
            Some(&FixedTools(None))
        )
        .is_some(),
        "but a server that is simply not there still is"
    );
    assert!(
        gate_probe_is_authorized(&gate.probe, level, Some(&StillConnecting)).is_err(),
        "and the authority check refuses either way, since the probe cannot run"
    );
    assert_eq!(
        schedule_withheld(&SchedulerMemory::default(), &schedule, Some(level), None),
        Withheld::Undetermined,
        "a reader with no dispatcher has not established that the schedule is fine; it has \
             established nothing, and `meka schedule list` renders that as `?` rather than as the \
             blank cell that means healthy"
    );
}

/// The point of the whole permission split: a read-only tool call is not a bare `sh -c`, so
/// holding it to `unrestricted` would leave gating unavailable to everyone below it, which at
/// the default `workspace` is most people.
#[test]
fn a_read_only_tool_gate_is_allowed_at_read() {
    let tools = FixedTools(Some(crate::permission::Permission::Read));
    assert!(
        gate_probe_is_authorized(
            &tool_probe(),
            crate::permission::Permission::Read,
            Some(&tools)
        )
        .is_ok()
    );
}

/// A tool that resolved to `read` when the schedule was written but resolves higher today.
/// Re-resolving at fire time is what catches it; trusting the level recorded at creation would
/// keep calling it.
#[test]
fn a_tool_that_now_resolves_above_read_stops_being_a_gate() {
    let tools = FixedTools(Some(crate::permission::Permission::Unrestricted));
    let refusal = gate_probe_is_authorized(
        &tool_probe(),
        crate::permission::Permission::Unrestricted,
        Some(&tools),
    )
    .expect_err("a tool that can act is not a question");
    assert_eq!(
        refusal,
        GateRefusal::ToolNotReadOnly(crate::permission::Permission::Unrestricted)
    );
    // At most `read`, not exactly `read`: a tool pinned to `none` asks even less.
    assert!(
        gate_probe_is_authorized(
            &tool_probe(),
            crate::permission::Permission::Unrestricted,
            Some(&FixedTools(Some(crate::permission::Permission::None))),
        )
        .is_ok(),
        "a tool that needs nothing is a question a gate may ask"
    );
}

/// The session dropped below what the tool needs.
#[test]
fn a_tool_gate_stops_once_the_session_falls_below_read() {
    let tools = FixedTools(Some(crate::permission::Permission::Read));
    let refusal = gate_probe_is_authorized(
        &tool_probe(),
        crate::permission::Permission::None,
        Some(&tools),
    )
    .expect_err("`none` cannot call even a read-only tool");
    assert_eq!(refusal, GateRefusal::SessionBelowTool);
}

/// An unknown name and a disconnected server are the same answer, and both decline rather than
/// fire. A gate that could not be evaluated has not passed.
#[test]
fn an_unresolvable_tool_declines_rather_than_fires() {
    for tools in [FixedTools(None), FixedTools(None)] {
        let refusal = gate_probe_is_authorized(
            &tool_probe(),
            crate::permission::Permission::Unrestricted,
            Some(&tools),
        )
        .expect_err("nothing to resolve against");
        assert_eq!(refusal, GateRefusal::ToolUnavailable);
    }
    // And a process with no dispatcher at all reads the same way.
    let refusal = gate_probe_is_authorized(
        &tool_probe(),
        crate::permission::Permission::Unrestricted,
        None,
    )
    .expect_err("this process cannot dispatch tools");
    assert_eq!(refusal, GateRefusal::ToolUnavailable);
}

/// The shell bar is unchanged, and unchanged for its own reason: a bare `sh -c` on a timer with
/// Meka's environment is not made safer by the probe split.
#[test]
fn a_shell_gate_still_needs_unrestricted() {
    let probe = GateProbe::Shell {
        command: "true".to_string(),
    };
    for level in [
        crate::permission::Permission::None,
        crate::permission::Permission::Read,
        crate::permission::Permission::Workspace,
    ] {
        assert_eq!(
            gate_probe_is_authorized(&probe, level, None),
            Err(GateRefusal::ShellNeedsUnrestricted),
            "a shell gate must not run at {level}"
        );
    }
    assert!(
        gate_probe_is_authorized(&probe, crate::permission::Permission::Unrestricted, None).is_ok()
    );
}

/// `gate_kind` and `gate_spec_json` are written together, so disagreement means a hand-edited
/// or damaged row. Resolving it to whichever half happens to parse would run a gate the
/// operator did not write.
#[test]
fn a_gate_kind_that_contradicts_its_spec_is_refused() {
    let spec = r#"{"shell":{"command":"true"},"when":"changed"}"#;
    let error = Gate::from_stored("tool", spec, None, crate::permission::Permission::Read)
        .expect_err("the two columns disagree");
    assert!(error.contains("does not match its spec"), "{error}");
}

#[test]
fn truncate_gate_output_caps_and_marks() {
    let short = truncate_gate_output("  brief  ");
    assert_eq!(short, "brief");

    let long = truncate_gate_output(&"x".repeat(GATE_OUTPUT_BYTES * 2));
    assert!(long.len() < GATE_OUTPUT_BYTES * 2);
    assert!(long.ends_with("[gate output truncated]"));
}

/// Truncation cuts by byte offset, so a multi-byte character straddling the limit would panic a
/// naive slice.
#[test]
fn truncate_gate_output_cuts_on_a_character_boundary() {
    // Three bytes wide, and the limit is not a multiple of three, so the cut lands
    // mid-character and the walk-back actually runs. A two-byte character would divide
    // the even limit exactly and never exercise it.
    assert_ne!(GATE_OUTPUT_BYTES % 3, 0, "fixture relies on a ragged cut");
    let multibyte = "☃".repeat(GATE_OUTPUT_BYTES);
    let truncated = truncate_gate_output(&multibyte);
    assert!(truncated.ends_with("[gate output truncated]"));
}

/// A gate's `gate_spec_json` is read only in the shape this build writes it, for every probe and
/// every predicate.
#[test]
fn every_key_a_gate_spec_writes_is_required() {
    let probes = [
        GateProbe::Shell {
            command: "true".to_string(),
        },
        GateProbe::Tool {
            name: "web_fetch".to_string(),
            arguments: serde_json::json!({"url": "https://example.com"}),
        },
    ];
    let predicates = [
        GatePredicate::Changed,
        GatePredicate::Succeeded,
        GatePredicate::Matches {
            pattern: "x".to_string(),
        },
        GatePredicate::At {
            pointer: "/a".to_string(),
            is: PointerTest::NotEmpty,
        },
    ];
    for probe in &probes {
        for when in &predicates {
            let spec = GateSpec {
                probe: probe.clone(),
                when: when.clone(),
            };
            assert_eq!(
                crate::conversation::testing::keys_a_decode_fills_in(&spec),
                Vec::<String>::new()
            );
        }
    }
}
