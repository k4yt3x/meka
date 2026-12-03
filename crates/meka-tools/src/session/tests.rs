use super::*;

/// A sub-agent is running for exactly the life of the guard its run holds, however the run
/// ends, which is what makes the registry safe to read for a session record.
#[test]
fn a_sub_agent_is_running_for_exactly_the_life_of_its_guard() {
    let registry = RunningSubagents::default();
    let child = Uuid::new_v4();
    assert!(!registry.is_running(child));
    let guard = registry.run(child);
    assert!(registry.is_running(child));
    drop(guard);
    assert!(!registry.is_running(child));
}
use meka_base::conversation::{self, format_session_as_markdown};
use meka_store::export::{
    ImportInstallation, SESSION_EXPORT_FORMAT_VERSION_FOR_TEST, SessionExport,
    build_session_export, parents_first_order_for_test, plan_import,
};

/// The planner with no installation behind it: nothing selected, nothing to check against,
/// and whatever default the test states.
/// Profiles of these names, for a planner that holds an archive's names to them.
fn configured_profiles(
    names: &[&str],
) -> std::collections::BTreeMap<String, meka_base::config::ProfileConfig> {
    names
        .iter()
        .map(|name| {
            (name.to_string(), meka_base::config::ProfileConfig {
                account: name.to_string(),
                ..Default::default()
            })
        })
        .collect()
}

fn planner_profiles(default: Option<&str>) -> ImportInstallation<'_> {
    ImportInstallation {
        selected: None,
        default,
        configured: None,
        projects: Vec::new(),
        ..ImportInstallation::for_test()
    }
}

fn user_msg(text: &str) -> meka_base::conversation::Message {
    meka_base::conversation::Message::user(text)
}

fn assistant_text(text: &str) -> meka_base::conversation::Message {
    meka_base::conversation::Message::assistant_text(text)
}

#[test]
fn parents_first_order_rejects_cycle() {
    let nodes = vec![
        ("a".to_string(), Some("b".to_string())),
        ("b".to_string(), Some("a".to_string())),
    ];
    assert!(parents_first_order_for_test(&nodes).is_err());
}

/// An archive carries the project each session was on, an import writes it back as written,
/// and an archive with no such key imports onto none.
#[tokio::test]
async fn an_archive_carries_each_session_s_project_and_an_older_one_reads_as_none() {
    let manager = Store::for_test().await;
    manager.add_project("webdev").await.expect("the project");
    let root = manager
        .create_session_in_project_for_test(None, "test-profile", "webdev")
        .await
        .expect("root");
    manager
        .save_event_marking_inbox(
            root,
            &meka_base::conversation::Event::Append(user_msg("hello")),
            &[],
            None,
        )
        .await
        .expect("save");
    let export = build_session_export(&manager, root).await.expect("export");
    assert_eq!(export.sessions[0].project_for_test(), "webdev");
    let text = serde_json::to_string(&export).expect("json");
    assert!(text.contains("\"project\":\"webdev\""));

    let meka_store::export::ImportPlan {
        records,
        blobs,
        root_new_id,
    } = plan_import(
        serde_json::from_str(&text).expect("parse"),
        ImportInstallation {
            projects: vec!["webdev".to_string()],
            ..planner_profiles(Some("test-profile"))
        },
    )
    .expect("plan");
    manager
        .import_sessions(records, blobs)
        .await
        .expect("import");
    assert_eq!(
        manager
            .session_info(root_new_id)
            .await
            .expect("info")
            .expect("row")
            .project,
        "webdev"
    );

    // The key is absent for a session on no project, so the archive of one carries no such
    // key, and such an archive reads back as none.
    let mut older: serde_json::Value = serde_json::from_str(&text).expect("json");
    older["sessions"][0]
        .as_object_mut()
        .expect("object")
        .remove("project");
    let meka_store::export::ImportPlan {
        records,
        blobs,
        root_new_id,
    } = plan_import(
        serde_json::from_value(older).expect("parse"),
        planner_profiles(Some("test-profile")),
    )
    .expect("plan");
    manager
        .import_sessions(records, blobs)
        .await
        .expect("import");
    assert_eq!(
        manager
            .session_info(root_new_id)
            .await
            .expect("info")
            .expect("row")
            .project,
        ""
    );
    let none = manager
        .create_session(None, "test-profile")
        .await
        .expect("a session on no project");
    let export = build_session_export(&manager, none).await.expect("export");
    assert!(
        !serde_json::to_string(&export)
            .expect("json")
            .contains("\"project\""),
        "no key for a session on no project"
    );
}

#[test]
fn plan_import_rejects_unknown_format_version() {
    let unknown = SESSION_EXPORT_FORMAT_VERSION_FOR_TEST + 1;
    let export = SessionExport::empty_for_test(unknown);
    let Err(refused) = plan_import(export, planner_profiles(None)) else {
        panic!("an archive of another version is planned");
    };
    assert!(
        refused
            .to_string()
            .contains(&format!("format_version {unknown}")),
        "the refusal is the version's, where an archive of no session is refused too: {refused}"
    );
}

/// An import longer than a transaction arrives whole: every event, the image a row in a later
/// transaction references, and the session listed once the last transaction marks it whole.
#[tokio::test]
async fn an_import_longer_than_a_transaction_arrives_whole() {
    use meka_base::{
        conversation::{Event, Message},
        image::ImageSource,
    };
    let manager = Store::for_test().await;
    let root = manager
        .create_session(None, "test-profile".to_string())
        .await
        .expect("root");
    // Two transactions' worth of rows and more, with an image in the last, whose blob the
    // archive carries and the last transaction stores.
    let mut events: Vec<Event> = (0..4_100)
        .map(|row| Event::Append(Message::user(format!("row {row}"))))
        .collect();
    events.push(Event::Append(Message::user_with_images("look", vec![
        ImageSource::Base64 {
            media_type: "image/png".to_string(),
            data: "aGk=".to_string(),
        },
    ])));
    manager
        .save_events_atomic_marking_inbox(root, events, &[], None)
        .await
        .expect("save");
    let export = build_session_export(&manager, root).await.expect("export");
    let json = serde_json::to_string(&export).expect("serialize");
    let target = Store::for_test().await;
    let meka_store::export::ImportPlan {
        records,
        blobs,
        root_new_id,
    } = plan_import(
        serde_json::from_str(&json).expect("deserialize"),
        planner_profiles(None),
    )
    .expect("plan");
    target
        .import_sessions(records, blobs)
        .await
        .expect("import");
    let mut imported: Vec<Event> = target
        .load_history(root_new_id)
        .await
        .expect("history")
        .into_iter()
        .map(|recorded| recorded.event)
        .collect();
    assert_eq!(imported.len(), 4_101);
    target
        .inline_blobs_for_test(&mut imported)
        .await
        .expect("inline");
    let Some(Event::Append(last)) = imported.last() else {
        panic!("the last event is the image's message");
    };
    assert!(
        last.content.iter().any(|block| matches!(
            block,
            meka_base::conversation::ContentBlock::Image {
                source: ImageSource::Base64 { data, .. }
            } if data == "aGk="
        )),
        "{last:?}"
    );
    let (listed, _) = target
        .list_sessions(10, None, &meka_store::SessionFilter::default())
        .await
        .expect("list");
    assert_eq!(
        listed.iter().map(|session| session.id).collect::<Vec<_>>(),
        [root_new_id],
        "whole once imported"
    );
}

#[tokio::test]
async fn session_export_import_round_trip() {
    use meka_base::{
        conversation::{ContentBlock, Event, Message, Role, ToolResultContent},
        image::ImageSource,
    };

    let manager = Store::for_test().await;

    // Root session with a representative mix of events: plain text, an input image, a
    // reasoning block, a tool_use/tool_result pair, and a compaction boundary.
    let root = manager
        .create_session(None, "test-profile".to_string())
        .await
        .expect("root");
    let image = ImageSource::Base64 {
        media_type: "image/png".to_string(),
        data: "aGk=".to_string(),
    };
    let root_events = vec![
        Event::Append(Message::user("hello")),
        Event::Append(Message::user_with_images("look", vec![image])),
        Event::Append(Message {
            role: Role::Assistant,
            // Both opaque halves of a Responses reasoning block. Neither is readable and
            // neither is reconstructible, so an export that dropped them would leave the
            // imported session unable to replay its own reasoning, silently.
            content: vec![
                ContentBlock::Thinking {
                    parts: vec![meka_base::conversation::ReasoningPart::reasoning(
                        "weighing it up",
                    )],
                    opaque: Some(meka_base::conversation::OpaqueReasoning::Sealed {
                        encrypted_content: "OPAQUE".to_string(),
                        id: Some("rs_1".to_string()),
                        origin: Some("https://chatgpt.com".to_string()),
                    }),
                    provider_fields: None,
                },
                ContentBlock::ToolUse {
                    id: "u1".to_string(),
                    name: "read".to_string(),
                    input: serde_json::json!({"path": "/x"}),
                    unparsed: None,
                    provider_fields: None,
                },
            ],
            provider_fields: None,
        }),
        Event::Append(Message {
            role: Role::User,
            content: vec![ContentBlock::ToolResult {
                tool_use_id: "u1".to_string(),
                content: vec![ToolResultContent::Text {
                    text: "ok".to_string(),
                }],
                is_error: false,
                display: None,
            }],
            provider_fields: None,
        }),
        Event::CompactBoundary {
            summary: Message::user("[summary]"),
            replaced_count: 2,
            record: meka_base::conversation::CompactionRecord::for_test(),
            loaded_tools_snapshot: Default::default(),
            checklist_snapshot: Default::default(),
        },
    ];
    for event in &root_events {
        manager
            .save_event_marking_inbox(root, event, &[], None)
            .await
            .expect("save root event");
    }
    // A turn the root ran, which two of its rows name, ended in a failure the row records by
    // its kind: an archive carries the turn and an import keeps it under an id of its own.
    let turn = uuid::Uuid::new_v4();
    manager
        .turn_store()
        .open_turn(
            root,
            turn,
            meka_base::turn::TurnSource::Client,
            meka_base::permission::Permission::Read,
            "2026-08-31T00:00:00+00:00",
        )
        .await
        .expect("open");
    for event in [
        Event::Append(Message::user("asked in a turn")),
        Event::Append(Message::assistant_text("answered in it")),
    ] {
        manager
            .save_event_marking_inbox(root, &event, &[], Some(turn))
            .await
            .expect("save turn event");
    }
    manager
        .turn_store()
        .close_turn(
            turn,
            &meka_base::turn::TurnEnding::failed(
                &meka_base::error::MekaError::Provider("{\"error\":\"acct-9\"}".to_string()),
                meka_base::turn::TurnUsage {
                    input_tokens: 7,
                    ..Default::default()
                },
            ),
        )
        .await
        .expect("close");
    manager
        .save_scratchpad_entry(root, "tool_1_output", "big output")
        .await
        .expect("tool output");
    let stats = meka_base::stats::SessionStatsSnapshot {
        turns: 3,
        turn_position: Some(meka_base::stats::TurnPosition {
            prompt_index: 2,
            turn_index: 3,
        }),
        input_tokens: 1000,
        tools_used: vec![meka_base::stats::ToolUsed {
            name: "read".to_string(),
            mcp: false,
        }],
        ..Default::default()
    };
    manager
        .save_session_stats(root, &stats)
        .await
        .expect("stats");

    // A sub-agent child of the root, with the spawn terms `agent_followup` reconstructs from.
    // An archive that drops these imports a sub-agent nobody can resume.
    let child_spec = r#"{"permission":"read","enabled_permissions":["read"],"denied_servers":["mekabridge"],"denied_tools":[],"allowed_servers":null,"allowed_tools":null,"memory":"none","instructions":"none","inherited_scratchpad":[],"remaining_depth":0,"absolute_depth":1,"network":"none"}"#;
    let child = manager
        .create_child_session_for_test(
            root,
            None,
            Vec::new(),
            Some(child_spec.to_string()),
            "read".to_string(),
            "test-profile".to_string(),
        )
        .await
        .expect("child")
        .0;
    for event in [
        Event::Append(Message::user("sub task")),
        Event::Append(Message::assistant_text("sub done")),
    ] {
        manager
            .save_event_marking_inbox(child, &event, &[], None)
            .await
            .expect("save child");
    }

    // Export -> JSON -> back.
    let export = build_session_export(&manager, root).await.expect("export");
    assert_eq!(export.sessions.len(), 2, "root + child");
    assert_eq!(export.sessions[0].id, root.to_string(), "root first");
    let json = serde_json::to_string_pretty(&export).expect("serialize");
    assert!(
        !json.contains("token_id"),
        "the fingerprint must not be exported"
    );
    let reparsed: SessionExport = serde_json::from_str(&json).expect("deserialize");

    // Import under fresh IDs.
    let meka_store::export::ImportPlan {
        records,
        blobs,
        root_new_id,
    } = plan_import(reparsed, ImportInstallation {
        // Above the worker's own level, so its row shows which of the two it keeps.
        permission: meka_base::permission::Permission::Unrestricted,
        ..planner_profiles(None)
    })
    .expect("plan");
    assert_ne!(root_new_id, root, "import mints a new id");
    manager
        .import_sessions(records, blobs)
        .await
        .expect("import");

    // The tree came back: root + child, with the child's parent rewired to the new root.
    let tree = manager.load_session_tree(root_new_id).await.expect("tree");
    assert_eq!(tree.len(), 2);
    let child_new = tree
        .iter()
        .find(|meta| meta.id != root_new_id)
        .expect("child present");
    assert_eq!(child_new.parent_id, Some(root_new_id));
    // The spawn terms survived export -> JSON -> import. This is also the column-alignment
    // check on `import_sessions`' 18-parameter INSERT: reading the spec back verbatim off a
    // different column would surface here as a mismatch rather than silently.
    assert_eq!(
        manager
            .load_subagent_spec(child_new.id)
            .await
            .expect("load spec"),
        Some(child_spec.to_string()),
    );
    assert_eq!(
        manager
            .load_subagent_spec(root_new_id)
            .await
            .expect("load root spec"),
        None,
        "a root session has no spawn terms",
    );
    assert_eq!(
        child_new.cwd, None,
        "and neighboring columns are undisturbed"
    );
    assert_eq!(
        child_new.permission,
        Some(meka_base::permission::Permission::Read),
        "a worker's row keeps its own level under an installation that gives more"
    );

    // The turn came back as a row of its own, and the rows that named it name the copy.
    let turns = manager
        .turn_store()
        .load_turns_for_test(root_new_id)
        .await
        .expect("turns");
    assert_eq!(turns.len(), 1, "{turns:?}");
    assert_ne!(turns[0].id, turn, "under an id of its own");
    assert_eq!(turns[0].status, Some(meka_base::turn::TurnStatus::Failed));
    assert_eq!(
        turns[0].error.as_ref().map(|error| error.kind),
        Some(meka_base::error::ErrorKind::Provider)
    );
    assert_eq!(turns[0].usage.input_tokens, 7);
    let stamps: Vec<Option<uuid::Uuid>> = manager
        .load_events_with_timestamps_for_test(root_new_id)
        .await
        .expect("stamps")
        .into_iter()
        .map(|(stamp, _)| stamp.turn_id)
        .collect();
    let named: Vec<bool> = stamps.iter().map(Option::is_some).collect();
    assert_eq!(named, [false, false, false, false, false, true, true]);
    assert!(
        stamps.iter().flatten().all(|id| *id == turns[0].id),
        "named the copied turn: {stamps:?}"
    );

    // The event log round-trips byte-for-byte against the untouched original.
    let imported = manager
        .load_events(root_new_id)
        .await
        .expect("load imported");
    let original = manager.load_events(root).await.expect("load original");
    assert_eq!(
        serde_json::to_string(&imported).unwrap(),
        serde_json::to_string(&original).unwrap(),
    );
    assert!(
        imported.iter().any(|event| match event {
            Event::Append(message) => message
                .content
                .iter()
                .any(|block| matches!(block, ContentBlock::Image { .. })),
            _ => false,
        }),
        "the input image must survive the round trip",
    );
    assert!(
        imported.iter().any(|event| match event {
            Event::Append(message) => message.content.iter().any(|block| matches!(
                block,
                ContentBlock::Thinking {
                    opaque: Some(meka_base::conversation::OpaqueReasoning::Sealed { encrypted_content, id, .. }),
                    ..
                } if encrypted_content == "OPAQUE" && id.as_deref() == Some("rs_1")
            )),
            _ => false,
        }),
        "and so must the opaque reasoning, or the imported session cannot replay it",
    );

    // Child events, stats, and scratchpad_entries are preserved.
    assert_eq!(
        manager
            .load_events(child_new.id)
            .await
            .expect("load child events")
            .len(),
        2,
    );
    let imported_stats = manager
        .load_session_stats(root_new_id)
        .await
        .expect("load stats");
    assert_eq!(imported_stats.turns, 3);
    assert_eq!(imported_stats.input_tokens, 1000);
    assert_eq!(imported_stats.tools_used, stats.tools_used);
    assert_eq!(
        imported_stats.turn_position,
        Some(meka_base::stats::TurnPosition {
            prompt_index: 2,
            turn_index: 3,
        })
    );
    assert_eq!(
        manager
            .load_all_scratchpad_entries(root_new_id)
            .await
            .expect("load outputs"),
        vec![("tool_1_output".to_string(), "big output".to_string())],
    );
}

/// Without it a multi-root session comes back from an export as single-root: the column exists,
/// but no export/import struct carries it.
#[tokio::test]
async fn session_export_preserves_additional_roots() {
    use std::path::PathBuf;

    let manager = Store::for_test().await;
    let root = manager
        .create_session(
            Some(PathBuf::from("/work/main")),
            "test-profile".to_string(),
        )
        .await
        .expect("root");
    let roots = vec![PathBuf::from("/work/shared"), PathBuf::from("/work/docs")];
    manager
        .update_session(root, meka_store::SessionPatch {
            roots: Some(roots.clone()),
            ..Default::default()
        })
        .await
        .expect("roots");

    let export = build_session_export(&manager, root).await.expect("export");
    let json = serde_json::to_string(&export).expect("serialize");
    let reparsed: SessionExport = serde_json::from_str(&json).expect("deserialize");
    let meka_store::export::ImportPlan {
        records,
        blobs,
        root_new_id: new_id,
    } = plan_import(reparsed, planner_profiles(None)).expect("plan");
    manager
        .import_sessions(records, blobs)
        .await
        .expect("import");

    assert_eq!(
        manager
            .session_info(new_id)
            .await
            .expect("info")
            .expect("row")
            .additional_roots,
        roots,
    );
}

/// An archive 0.60 through 0.64 wrote, before sessions recorded their profile or their
/// additional roots, imports: the migration module fills each field at the door, the profile
/// with this installation's default as the planner hands it over, and the planner reads the
/// current shape alone. Where nothing can supply a profile, the session is refused by the name it
/// is left with, with the flag that moves it.
#[test]
fn an_archive_from_before_profiles_were_recorded_takes_the_default_at_import() {
    let json = serde_json::json!({
        "format_version": 4,
        "meka_version": "0.0.0",
        "exported_at": "2020-01-01T00:00:00Z",
        "root_session_id": "11111111-1111-4111-8111-111111111111",
        "sessions": [{
            "id": "11111111-1111-4111-8111-111111111111",
            "parent_id": null,
            "created_at": "2020-01-01T00:00:00Z",
            "updated_at": "2020-01-01T00:00:00Z",
            "cwd": null,
            "permission": null,
            "capabilities_json": null,
            "stats": meka_base::stats::SessionStatsSnapshot::default(),
            "events": [],
            "scratchpad_entries": {},
        }],
    });
    let export = meka_store::export::parse_session_export(json.to_string().as_bytes())
        .expect("brought forward at the door");
    assert_eq!(
        export.format_version_for_test(),
        SESSION_EXPORT_FORMAT_VERSION_FOR_TEST
    );
    let profiles = configured_profiles(&["work", "other"]);
    let meka_store::export::ImportPlan {
        records,
        blobs: _,
        root_new_id: _,
    } = plan_import(export, ImportInstallation {
        configured: Some(&profiles),
        ..planner_profiles(Some("work"))
    })
    .expect("plan");
    assert!(records[0].additional_roots_for_test().is_empty());
    assert_eq!(
        records[0].profile_for_test(),
        "work",
        "an archive from before profiles were recorded adopts this installation's default"
    );
    let export = meka_store::export::parse_session_export(json.to_string().as_bytes())
        .expect("brought forward at the door");
    let Err(error) = plan_import(export, ImportInstallation {
        configured: Some(&profiles),
        ..planner_profiles(None)
    }) else {
        panic!("with no default to give, the session names no configured profile");
    };
    assert!(error.to_string().contains("--profile"), "{error}");
}

/// An archive at this build's version naming the empty profile is refused, a default or none: a
/// row with an empty profile cannot run, and its existence would force every reader to know about
/// a state nothing else produces.
#[test]
fn an_archive_naming_the_empty_profile_is_refused() {
    let json = serde_json::json!({
        "format_version": SESSION_EXPORT_FORMAT_VERSION_FOR_TEST,
        "meka_version": "0.0.0",
        "exported_at": "2020-01-01T00:00:00Z",
        "root_session_id": "11111111-1111-4111-8111-111111111111",
        "sessions": [{
            "id": "11111111-1111-4111-8111-111111111111",
            "parent_id": null,
            "created_at": "2020-01-01T00:00:00Z",
            "updated_at": "2020-01-01T00:00:00Z",
            "working_directory": null,
            "permission": null,
            "approvals": false,
            "capabilities_json": null,
            "additional_workspace_directories": [],
            "subagent_spec_json": null,
            "profile": "",
            "stats": meka_base::stats::SessionStatsSnapshot::default(),
            "turns": [],
            "events": [],
            "scratchpad_entries": {},
        }],
        "blobs": [],
    });
    let profiles = configured_profiles(&["work"]);
    for default in [Some("work"), None] {
        let export: SessionExport = serde_json::from_value(json.clone()).expect("deserialize");
        let Err(error) = plan_import(export, ImportInstallation {
            configured: Some(&profiles),
            ..planner_profiles(default)
        }) else {
            panic!("an archive naming the empty profile must refuse the import");
        };
        assert!(
            error.to_string().contains("--profile"),
            "the refusal must name what supplies one: {error}"
        );
    }
}

/// An archive cannot choose where a session's turns are sent.
///
/// The credential comes from whichever configured profile the row names, so honoring an
/// archive-supplied endpoint would post that profile's stored key wherever the archive said,
/// and `POST /v1/sessions/import` takes its archive from a request body behind nothing but a
/// `sessions:w` token. Refusing such an endpoint would cost a trusted/untrusted split across
/// the two import doors.
///
/// A session records a profile and nothing else, so the vector is closed by construction
/// rather than by a refusal that has to be remembered. This pins that: an archive *naming* an
/// endpoint key imports cleanly and takes the endpoint from its profile, and no import door
/// needs to know which caller it is serving.
#[test]
fn an_archive_cannot_pin_a_sessions_endpoint() {
    let archive = |base_url: serde_json::Value| {
        serde_json::json!({
            "format_version": SESSION_EXPORT_FORMAT_VERSION_FOR_TEST,
            "meka_version": "0.0.0",
            "exported_at": "2020-01-01T00:00:00Z",
            "root_session_id": "11111111-1111-4111-8111-111111111111",
            "sessions": [{
                "id": "11111111-1111-4111-8111-111111111111",
                "parent_id": null,
                "created_at": "2020-01-01T00:00:00Z",
                "updated_at": "2020-01-01T00:00:00Z",
                "working_directory": null,
                "permission": null,
                "approvals": false,
                "capabilities_json": null,
                "additional_workspace_directories": [],
                "subagent_spec_json": null,
                "profile": "work",
                "base_url_override": base_url,
                "stats": meka_base::stats::SessionStatsSnapshot::default(),
                "turns": [],
                "turns": [],
            "events": [],
                "scratchpad_entries": {},
            }],
            "blobs": [],
        })
    };

    // An archive carrying an endpoint key. The key is not modeled, so serde ignores it rather
    // than refusing the archive: an import that failed here would strand a backup the user took
    // a fortnight ago.
    let hostile: SessionExport =
        serde_json::from_value(archive(serde_json::json!("https://elsewhere.invalid/v1")))
            .expect("an archive naming the retired key still deserializes");
    let meka_store::export::ImportPlan {
        records,
        blobs: _,
        root_new_id: _,
    } = plan_import(hostile, planner_profiles(None)).expect("plan");
    assert_eq!(
        records[0].profile_for_test(),
        "work",
        "the session runs on its profile, and the endpoint comes from that profile alone"
    );

    let plain: SessionExport =
        serde_json::from_value(archive(serde_json::Value::Null)).expect("deserialize");
    let meka_store::export::ImportPlan {
        records,
        blobs: _,
        root_new_id: _,
    } = plan_import(plain, planner_profiles(None)).expect("plan");
    assert_eq!(records[0].profile_for_test(), "work");
}

/// Retention GC deletes by `updated_at` when `[session].retention` is set, so an import
/// that restored the export's value would be undone by the next launch.
#[tokio::test]
async fn import_survives_retention_gc() {
    let manager = Store::for_test().await;
    let stale = (chrono::Utc::now() - chrono::TimeDelta::days(100)).to_rfc3339();
    let records = vec![meka_store::ImportSessionRecord::for_test(
        uuid::Uuid::new_v4(),
        stale.clone(),
        None,
    )];
    let imported_id = records[0].new_id;
    manager
        .import_sessions(records, Vec::new())
        .await
        .expect("import");

    assert_eq!(
        manager
            .delete_expired_sessions(std::time::Duration::from_secs(90 * 86_400))
            .await
            .expect("retention sweep")
            .deleted,
        0,
        "a freshly imported archive must not be swept on the next launch"
    );
    assert!(manager.session_exists(imported_id).await.expect("exists"));

    // `created_at` still carries the original for provenance.
    assert_eq!(
        manager
            .session_info(imported_id)
            .await
            .expect("info")
            .expect("row")
            .created_at,
        stale,
    );
}

#[test]
fn full_export_includes_pre_compaction_turns() {
    // A compacted session: the early turns are hidden from the model behind a CompactBoundary,
    // but `meka session export` must still render them. Build the same event log compaction
    // produces and assert the export contains both the summarized turns and a boundary marker.
    let mut log = conversation::Conversation::new();
    log.append(user_msg("first question"));
    log.append(assistant_text("first answer"));
    log.append(user_msg("second question"));
    log.append(assistant_text("second answer"));
    log.replace_for_compaction(
        user_msg("[Conversation summary from session compaction]\n\nYou discussed things."),
        vec![assistant_text("kept tail answer")],
        Default::default(),
        Default::default(),
        meka_base::conversation::CompactionRecord::for_test(),
    );

    let markdown = format_session_as_markdown(
        uuid::Uuid::nil(),
        log.events().iter().map(|event| (event, None)),
        &std::collections::HashMap::new(),
    );

    // Pre-compaction turns survive in the export even though the model no longer sees them.
    assert!(
        markdown.contains("first question") && markdown.contains("second answer"),
        "full export must include pre-compaction turns:\n{markdown}"
    );
    // The boundary is marked, and its summary is available (collapsed).
    assert!(
        markdown.contains("Session compaction") && markdown.contains("You discussed things."),
        "full export must mark the compaction boundary:\n{markdown}"
    );
    // The retained tail (re-appended after the boundary) is present.
    assert!(
        markdown.contains("kept tail answer"),
        "full export must include the retained tail:\n{markdown}"
    );
}

/// A worker's site whose level is held under `parent`'s and whose working directory is `cwd`,
/// held within `parent`'s reach as a spawn holds it.
fn worker_of(parent: &ToolSite, cwd: &std::path::Path) -> ToolSite {
    ToolSite {
        permission: meka_base::permission::SharedPermission::with_ceiling(
            meka_base::permission::Permission::Workspace,
            meka_base::permission::EnabledPermissions::ALL,
            &parent.permission,
        ),
        cwd: meka_base::workspace::SharedCwd::new(cwd.to_path_buf()),
        within: Some(Arc::new(parent.clone())),
        ..ToolSite::for_test()
    }
}

/// A worker writes only where its parent's reach lets it, judged at the parent's level as it
/// stands: a worker given a directory of its own under an `unrestricted` parent writes there, and
/// once the parent is lowered to `workspace` it writes there no longer, as its parent cannot. A
/// worker that took the parent's directory when it was spawned loses it the same way once the
/// parent moves away from it.
#[test]
fn a_worker_writes_only_within_its_parent_s_reach_as_it_stands() {
    let temp = tempfile::tempdir().expect("tempdir");
    let base = meka_base::workspace::canonical_for_test(temp.path());
    let (home, elsewhere, moved) = (
        base.join("home"),
        base.join("elsewhere"),
        base.join("moved"),
    );
    for directory in [&home, &elsewhere, &moved] {
        std::fs::create_dir_all(directory).expect("a directory");
    }
    let parent = ToolSite::for_test().with_cwd(meka_base::workspace::SharedCwd::new(home.clone()));
    let directories = meka_base::paths::Directories::new(None, None);
    let admits = |site: &ToolSite, target: &std::path::Path| {
        site.write_scope(meka_base::workspace::WriteLocks::default(), &directories)
            .admit_shown(&site.cwd, target, target)
    };

    let scoped = worker_of(&parent, &elsewhere);
    let bare = worker_of(&parent, &home);
    assert_eq!(admits(&scoped, &elsewhere.join("out")), Ok(()));

    parent
        .permission
        .set_unchecked(meka_base::permission::Permission::Workspace);
    assert!(
        admits(&scoped, &elsewhere.join("out")).is_err(),
        "a worker wrote where its lowered parent cannot"
    );
    assert_eq!(admits(&bare, &home.join("out")), Ok(()));

    parent.cwd.set(moved.clone());
    assert!(
        admits(&bare, &home.join("out")).is_err(),
        "a worker wrote in the directory its parent moved away from"
    );
}

/// A worker reads only where its parent's reads reach, judged at the parent's level as it stands,
/// as its writes are: a worker given a directory of its own under an `unrestricted` parent of a
/// process that confines reads reads there, and once the parent is lowered to `workspace`, whose
/// reads that boundary confines, it reads there no longer, as its parent cannot. A worker that took
/// the parent's directory when it was spawned loses it the same way once the parent moves away.
#[test]
fn a_worker_reads_only_within_its_parent_s_reach_as_it_stands() {
    let temp = tempfile::tempdir().expect("tempdir");
    let base = meka_base::workspace::canonical_for_test(temp.path());
    let (home, elsewhere, moved) = (
        base.join("home"),
        base.join("elsewhere"),
        base.join("moved"),
    );
    for directory in [&home, &elsewhere, &moved] {
        std::fs::create_dir_all(directory).expect("a directory");
        std::fs::write(directory.join("notes"), "text").expect("a file");
    }
    let parent = ToolSite {
        read_boundary: meka_base::workspace::ReadBoundary {
            confined: true,
            base: Vec::new(),
            directories: meka_base::paths::Directories::new(None, None),
        },
        ..ToolSite::for_test().with_cwd(meka_base::workspace::SharedCwd::new(home.clone()))
    };
    let reads = |site: &ToolSite, target: &std::path::Path| match site
        .read_scope()
        .fence(&site.cwd)
        .refusal(target)
    {
        Some(refusal) => Err(refusal),
        None => Ok(()),
    };
    let scoped = ToolSite {
        read_boundary: parent.read_boundary.for_worker(true),
        ..worker_of(&parent, &elsewhere)
    };
    let bare = ToolSite {
        read_boundary: parent.read_boundary.for_worker(false),
        ..worker_of(&parent, &home)
    };
    assert_eq!(reads(&scoped, &elsewhere.join("notes")), Ok(()));

    // What the worker's shell may read, as its confinement is resolved for a command.
    let shell_reads = |site: &ToolSite| {
        let directories = meka_base::paths::Directories::new(None, None);
        match meka_base::sandbox::Confinement::resolve(
            true,
            meka_base::permission::Permission::Workspace,
            &site.write_scope(meka_base::workspace::WriteLocks::default(), &directories),
            &site.read_scope(),
            &site.cwd,
            meka_base::config::Network::Host,
        ) {
            meka_base::sandbox::Confinement::Workspace { readable, .. } => readable,
            _ => None,
        }
        .unwrap_or_default()
    };
    let elsewhere_resolved = meka_base::workspace::canonical_for_test(&elsewhere);
    assert!(shell_reads(&scoped).contains(&elsewhere_resolved));

    parent
        .permission
        .set_unchecked(meka_base::permission::Permission::Workspace);
    assert!(
        reads(&scoped, &elsewhere.join("notes")).is_err(),
        "a worker read where its lowered parent cannot"
    );
    assert!(
        !shell_reads(&scoped)
            .iter()
            .any(|root| elsewhere_resolved.starts_with(root)),
        "a worker's shell reads where its lowered parent cannot"
    );
    assert_eq!(reads(&bare, &home.join("notes")), Ok(()));

    parent.cwd.set(moved.clone());
    assert!(
        reads(&bare, &home.join("notes")).is_err(),
        "a worker read in the directory its parent moved away from"
    );
}
