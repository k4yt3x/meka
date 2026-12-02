use super::*;

/// A turn a compaction kept that the turn sweep then takes is told by its copy, which holds
/// what was said, not the context's rewrite of it: the reasoning the view took out, and the
/// reply's record.
#[tokio::test]
async fn a_released_copy_holds_what_its_row_held() {
    use meka_base::conversation::{
        ContentBlock, Event, Message, ReplyRecord, Role, Stop, StopReason,
    };
    let store = crate::Store::for_test().await;
    let id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("session");
    let (old, new) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
    let long_ago = (chrono::Utc::now() - chrono::TimeDelta::days(90)).to_rfc3339();
    let recent = chrono::Utc::now().to_rfc3339();
    for (turn, at) in [(old, &long_ago), (new, &recent)] {
        store
            .turn_store()
            .open_turn(
                id,
                turn,
                meka_base::turn::TurnSource::Client,
                meka_base::permission::Permission::Read,
                at,
            )
            .await
            .expect("turn");
    }
    let answer = Message {
        role: Role::Assistant,
        content: vec![
            ContentBlock::RedactedThinking {
                data: "sealed".to_string(),
                provider_fields: None,
            },
            ContentBlock::Text {
                text: "Seen.".to_string(),
                provider_fields: None,
            },
        ],
        provider_fields: None,
    };
    let record = ReplyRecord {
        stop: Some(Stop::of(StopReason::EndTurn)),
        cut: None,
        model: Some("a-model".to_string()),
        profile: None,
        usage: None,
        provider_fields: None,
    };
    store
        .save_events_atomic_marking_inbox(
            id,
            vec![
                crate::RecordedEvent::from(Event::Append(Message::user("look?"))),
                crate::RecordedEvent::reply(answer.clone(), record.clone()),
                // Claude rejected a signature: the view takes the thinking out.
                Event::Unsign.into(),
            ],
            &[],
            Some(old),
        )
        .await
        .expect("save");
    store
        .turn_store()
        .close_turn(
            old,
            &meka_base::turn::TurnEnding::succeeded(
                StopReason::EndTurn,
                meka_base::turn::TurnUsage::default(),
            ),
        )
        .await
        .expect("close");
    store
        .run_sql_for_test(&format!(
            "UPDATE turns SET ended_at = '{long_ago}' WHERE id = '{old}'"
        ))
        .await;
    store
        .save_event(id, &Event::Append(Message::user("next?")), Some(new))
        .await
        .expect("save");
    let boundary = Event::CompactBoundary {
        summary: Message::user("summary"),
        replaced_count: 3,
        record: meka_base::conversation::CompactionRecord::for_test(),
        loaded_tools_snapshot: Default::default(),
        checklist_snapshot: Default::default(),
    };
    // The view's tail, as the compaction copies it: the reply without its thinking.
    store
        .save_compaction(
            id,
            &boundary,
            &[
                Message::user("look?"),
                Message::assistant_text("Seen."),
                Message::user("next?"),
            ],
            Some(new),
        )
        .await
        .expect("compaction");
    let swept = store
        .delete_expired_turns(chrono::Utc::now() - chrono::TimeDelta::days(30), None)
        .await
        .expect("sweep");
    assert!(swept.rows > 0, "the earlier turn goes");
    let told = store
        .load_events_with_timestamps(id)
        .await
        .expect("load")
        .into_iter()
        .find_map(|(stamp, event)| match event {
            Event::Append(message) if message.role == Role::Assistant => {
                Some((message, stamp.reply))
            }
            _ => None,
        })
        .expect("the copy tells the reply");
    assert_eq!(told, (answer, Some(record)));
}

/// A turn sweep that takes the turns a retry's rewrite reached back into leaves that rewrite
/// unable to replay below the compaction that kept its message, and the archive of what is
/// left still imports, the copy still standing for the row it was said in.
#[tokio::test]
async fn an_archive_exported_after_a_sweep_imports_a_rewritten_copy() {
    use meka_base::conversation::{Event, Message};
    let store = crate::Store::for_test().await;
    let id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("session");
    let (old, new) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
    let long_ago = (chrono::Utc::now() - chrono::TimeDelta::days(90)).to_rfc3339();
    let recent = chrono::Utc::now().to_rfc3339();
    for (turn, at) in [(old, &long_ago), (new, &recent)] {
        store
            .turn_store()
            .open_turn(
                id,
                turn,
                meka_base::turn::TurnSource::Client,
                meka_base::permission::Permission::Read,
                at,
            )
            .await
            .expect("turn");
    }
    for message in [Message::user("one?"), Message::assistant_text("One.")] {
        store
            .save_event(id, &Event::Append(message), Some(old))
            .await
            .expect("save");
    }
    store
        .turn_store()
        .close_turn(
            old,
            &meka_base::turn::TurnEnding::succeeded(
                meka_base::conversation::StopReason::EndTurn,
                meka_base::turn::TurnUsage::default(),
            ),
        )
        .await
        .expect("close");
    store
        .run_sql_for_test(&format!(
            "UPDATE turns SET ended_at = '{long_ago}' WHERE id = '{old}'"
        ))
        .await;
    for event in [
        Event::Append(Message::user("two?")),
        // The retry reaches back past its own prompt into the turn before.
        Event::Repair {
            replaced_count: 2,
            messages: vec![
                Message::assistant_text("One."),
                Message::user("two, degraded?"),
            ],
        },
    ] {
        store.save_event(id, &event, Some(new)).await.expect("save");
    }
    let boundary = Event::CompactBoundary {
        summary: Message::user("summary"),
        replaced_count: 3,
        record: meka_base::conversation::CompactionRecord::for_test(),
        loaded_tools_snapshot: Default::default(),
        checklist_snapshot: Default::default(),
    };
    store
        .save_compaction(id, &boundary, &[Message::user("two, degraded?")], Some(new))
        .await
        .expect("compaction");
    let swept = store
        .delete_expired_turns(chrono::Utc::now() - chrono::TimeDelta::days(30), None)
        .await
        .expect("sweep");
    assert_eq!(swept.rows, 2, "the earlier turn goes");
    let archive = build_session_export(&store, id).await.expect("export");
    let links: Vec<Option<usize>> = archive.sessions[0]
        .events
        .iter()
        .map(|event| event.copy_of)
        .collect();
    assert_eq!(
        links,
        [None, None, None, Some(0), None],
        "the copy stands for its row, and the repair after it restates the view"
    );
    let plan = plan_import(archive, ImportInstallation {
        selected: None,
        default: Some("test-profile"),
        configured: None,
        projects: Vec::new(),
        ..ImportInstallation::for_test()
    })
    .expect("imports");
    assert_eq!(plan.records[0].events[3].copy_of, Some(0));
}

/// An archive of another version is refused by its version, which names the remedy, and not by
/// the first field its shape lacks: the session here holds `tool_outputs` and nothing this
/// build reads, and the message must not say so.
#[test]
fn an_archive_of_another_version_is_refused_by_its_version_before_its_shape() {
    let archive = br#"{"format_version": 2, "sessions": [{"tool_outputs": {}}]}"#;
    let Err(error) = parse_session_export(archive) else {
        panic!("an archive of another version must be refused");
    };
    let error = error.to_string();
    assert!(error.contains("format_version 2"), "{error}");
    assert!(!error.contains("missing field"), "{error}");
}

/// The reader takes the current shape alone: a current-version archive missing a field the
/// exporter always writes is refused by that field, never defaulted. Anything older reaches
/// the migration module's conversion instead, which is the one place that may fill one in.
/// `subagent_spec_json` is not in the list: an absent `Option` reads as `null` by serde's own
/// rule, the same way `title` and `pinned_at` do.
#[test]
fn a_current_archive_missing_a_field_is_refused_rather_than_defaulted() {
    let mut archive = serde_json::to_value(archive_on("work")).expect("serialize");
    for field in [
        "approvals",
        "additional_workspace_directories",
        "profile",
        "turns",
    ] {
        let mut lacking = archive.clone();
        lacking["sessions"][0]
            .as_object_mut()
            .expect("session")
            .remove(field);
        let Err(error) = parse_session_export(lacking.to_string().as_bytes()) else {
            panic!("`{field}` must be required");
        };
        assert!(error.to_string().contains(field), "{error}");
    }
    archive.as_object_mut().expect("root").remove("blobs");
    assert!(
        parse_session_export(archive.to_string().as_bytes()).is_err(),
        "`blobs` must be required"
    );
}

/// An archive at `format_version` 21 reads as this build's version, each copy a compaction kept
/// saying where it was said: the event it copies.
#[test]
fn a_format_21_archive_is_read_with_its_copies_saying_where_they_were_said() {
    let mut archive = serde_json::to_value(archive_on("work")).expect("serialize");
    archive["format_version"] = 21.into();
    let said = |text: &str, at: &str, copy_of: Option<usize>| {
        serde_json::json!({
            "at": at,
            "event": {"Append": meka_base::conversation::Message::user(text)},
            "turn_id": null,
            "copy_of": copy_of,
        })
    };
    archive["sessions"][0]["events"] = serde_json::json!([
        said("kept", "when it was said", None),
        said("kept", "when it was kept", Some(0)),
    ]);
    let read = parse_session_export(archive.to_string().as_bytes()).expect("brought forward");
    assert_eq!(read.format_version, SESSION_EXPORT_FORMAT_VERSION);
    let says: Vec<Option<&str>> = read.sessions[0]
        .events
        .iter()
        .map(|event| event.said_at.as_deref())
        .collect();
    assert_eq!(says, [None, Some("when it was said")]);
}

/// Where a message was said is a stamp like the others: one that is not RFC 3339 is refused,
/// one in another zone is read in UTC, and one on anything but a message is refused, since
/// only a message is said.
#[test]
fn an_archive_s_said_stamps_are_read_as_every_stamp_is() {
    let profiles = configured(&["work"]);
    let plan = |events: serde_json::Value| {
        let mut archive = serde_json::to_value(archive_on("work")).expect("serialize");
        archive["sessions"][0]["events"] = events;
        plan_import(
            serde_json::from_value(archive).expect("an archive"),
            ImportInstallation {
                selected: None,
                default: Some("work"),
                configured: Some(&profiles),
                projects: Vec::new(),
                ..ImportInstallation::for_test()
            },
        )
    };
    let said_at = |event: serde_json::Value, at: &str| {
        serde_json::json!([{
            "at": "2020-01-01T00:00:00Z",
            "event": event,
            "turn_id": null,
            "copy_of": null,
            "said_at": at,
        }])
    };
    let message = || serde_json::json!({"Append": meka_base::conversation::Message::user("kept")});
    let refused = refusal(plan(said_at(message(), "yesterday")));
    assert!(refused.contains("`said_at`"), "{refused}");
    let read = plan(said_at(message(), "2020-01-01T02:00:00+02:00")).expect("plans");
    assert_eq!(
        read.records[0].events[0]
            .said
            .as_ref()
            .map(|said| said.created_at.as_str()),
        Some("2020-01-01T00:00:00+00:00")
    );
    let refused = refusal(plan(said_at(
        serde_json::json!("Unsign"),
        "2020-01-01T00:00:00Z",
    )));
    assert!(refused.contains("only a message"), "{refused}");
}

/// A one-session archive whose session ran on `profile`.
fn archive_on(profile: &str) -> SessionExport {
    serde_json::from_value(serde_json::json!({
        "format_version": SESSION_EXPORT_FORMAT_VERSION,
        "meka_version": "test",
        "exported_at": "now",
        "root_session_id": "11111111-1111-4111-8111-111111111111",
        "sessions": [{
            "id": "11111111-1111-4111-8111-111111111111",
            "parent_id": null,
            "created_at": "2020-01-01T00:00:00Z",
            "updated_at": "2020-01-01T00:00:00Z",
            "working_directory": null,
            "permission": "read",
            "approvals": false,
            "capabilities_json": null,
            "additional_workspace_directories": [],
            "subagent_spec_json": null,
            "profile": profile,
            "stats": meka_base::stats::SessionStatsSnapshot::default(),
            "turns": [],
            "events": [],
            "scratchpad_entries": {},
        }],
        "blobs": [],
    }))
    .expect("a well-formed archive")
}

fn configured(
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

fn refusal(outcome: meka_base::error::Result<ImportPlan>) -> String {
    match outcome {
        Ok(_) => panic!("the import must be refused"),
        Err(error) if error.kind() == meka_base::error::ErrorKind::InvalidBody => error.to_string(),
        Err(other) => panic!("the refusal must be the caller's to act on, got {other}"),
    }
}

/// An archive from another installation names the profile it ran on there. Written as it
/// stands, the row is a session every resume refuses by name; refused here, the remedy is the
/// one flag that moves a session.
#[test]
fn an_archive_naming_a_profile_this_installation_lacks_is_refused() {
    let profiles = configured(&["other"]);
    let message = refusal(plan_import(archive_on("work"), ImportInstallation {
        selected: None,
        default: Some("other"),
        configured: Some(&profiles),
        projects: Vec::new(),
        ..ImportInstallation::for_test()
    }));
    assert!(
        message.contains("'work'") && message.contains("--profile <name> session import"),
        "{message}"
    );
}

/// An archive stamp in another zone is stored in UTC, the shape every reader compares as text,
/// so it orders against the store's own stamps by the instant it names.
#[test]
fn an_archive_s_stamps_are_stored_in_utc() {
    let profiles = configured(&["work"]);
    let mut archive = archive_on("work");
    archive.sessions[0].created_at = "2020-01-01T05:00:00+05:00".to_string();
    let plan = plan_import(archive, ImportInstallation {
        selected: None,
        default: Some("work"),
        configured: Some(&profiles),
        projects: Vec::new(),
        ..ImportInstallation::for_test()
    })
    .expect("plans");
    assert_eq!(plan.records[0].created_at, "2020-01-01T00:00:00+00:00");
}

/// A link hides the copy from every history, so an archive may draw one only from a message to
/// an earlier message it repeats word for word, across a compaction: one onto a repair,
/// forward, onto other words, or with no boundary between, is refused.
#[test]
fn an_archive_link_is_refused_unless_it_repeats_an_earlier_message_across_a_compaction() {
    let profiles = configured(&["work"]);
    let plan = |events: serde_json::Value| {
        let mut archive = archive_on("work");
        archive.sessions[0].events = serde_json::from_value(events).expect("well-formed events");
        plan_import(archive, ImportInstallation {
            selected: None,
            default: Some("work"),
            configured: Some(&profiles),
            projects: Vec::new(),
            ..ImportInstallation::for_test()
        })
    };
    let saying = |text: &str, copy_of: Option<usize>| {
        serde_json::json!({
            "at": "2020-01-01T00:00:00Z",
            "event": {"Append": {"role": "user", "content": [{"type": "text", "text": text}]}},
            "turn_id": null,
            "copy_of": copy_of,
        })
    };
    let message = |copy_of: Option<usize>| saying("hi", copy_of);
    let repair = serde_json::json!({
        "at": "2020-01-01T00:00:00Z",
        "event": {"Repair": {"replaced_count": 1, "messages": []}},
        "turn_id": null,
        "copy_of": null,
    });
    let boundary = serde_json::json!({
        "at": "2020-01-01T00:00:00Z",
        "event": meka_base::conversation::Event::CompactBoundary {
            summary: meka_base::conversation::Message::user("the summary"),
            replaced_count: 1,
            record: meka_base::conversation::CompactionRecord::for_test(),
            loaded_tools_snapshot: Default::default(),
            checklist_snapshot: Default::default(),
        },
        "turn_id": null,
        "copy_of": null,
    });
    assert!(
        plan(serde_json::json!([
            message(None),
            boundary,
            message(Some(0))
        ]))
        .is_ok()
    );
    assert!(plan(serde_json::json!([message(None), message(Some(0))])).is_err());
    assert!(
        plan(serde_json::json!([
            message(None),
            boundary,
            saying("bye", Some(0))
        ]))
        .is_err()
    );
    assert!(plan(serde_json::json!([repair, boundary, message(Some(0))])).is_err());
    assert!(
        plan(serde_json::json!([
            message(Some(2)),
            boundary,
            message(None)
        ]))
        .is_err()
    );
}

/// A blob is served back under the label it carries, so an archive whose blob claims to be a
/// page rather than an image is refused, however well its bytes hash.
#[test]
fn an_archive_blob_labeled_as_anything_but_an_image_is_refused() {
    use base64::Engine;
    let profiles = configured(&["work"]);
    let bytes = b"<script>alert(1)</script>";
    let mut archive = archive_on("work");
    archive.blobs.push(ExportedBlob {
        hash: super::super::blobs::content_hash(bytes),
        media_type: "text/html".to_string(),
        data: base64::engine::general_purpose::STANDARD.encode(bytes),
    });
    let message = refusal(plan_import(archive, ImportInstallation {
        selected: None,
        default: Some("work"),
        configured: Some(&profiles),
        projects: Vec::new(),
        ..ImportInstallation::for_test()
    }));
    assert!(message.contains("'text/html'"), "{message}");
}

/// An image an archive's event carries inline becomes a blob served back under the label the
/// event gives it, so an event whose image claims to be a page is refused as a blob that does is,
/// and nothing of the archive is written.
#[tokio::test]
async fn an_inline_image_in_an_archive_event_labeled_as_anything_but_an_image_is_refused() {
    use base64::Engine;
    let profiles = configured(&["work"]);
    let bytes = b"<script>alert(1)</script>";
    let mut archive = archive_on("work");
    archive.sessions[0].events = serde_json::from_value(serde_json::json!([{
        "at": "2020-01-01T00:00:00Z",
        "event": {"Append": {"role": "user", "content": [
            {"type": "text", "text": "look"},
            {"type": "image", "source": {
                "type": "base64",
                "media_type": "text/html",
                "data": base64::engine::general_purpose::STANDARD.encode(bytes),
            }},
        ]}},
        "turn_id": null,
        "copy_of": null,
    }]))
    .expect("well-formed events");
    let plan = plan_import(archive, ImportInstallation {
        selected: None,
        default: Some("work"),
        configured: Some(&profiles),
        projects: Vec::new(),
        ..ImportInstallation::for_test()
    })
    .expect("the planner takes the archive");
    let store = crate::Store::for_test().await;
    let root = plan.root_new_id;
    let outcome = store.import_sessions(plan.records, plan.blobs).await;
    let Err(meka_base::error::MekaError::Usage(message)) = outcome else {
        panic!("an inline image labeled as a page is imported: {outcome:?}");
    };
    assert!(message.contains("'text/html'"), "{message}");
    assert!(!store.session_exists(root).await.expect("exists"));
    assert_eq!(store.blob_count().await.expect("count"), 0);
}

/// A current archive states every field its turns and boundaries record, so one that leaves a
/// turn's level, a boundary's checkpoint or its written summary out is refused by the name of
/// what it lacks, never read with a default in its place.
#[test]
fn a_current_archive_missing_a_recorded_field_is_refused_by_its_name() {
    let mut archive = archive_on("work");
    archive.sessions[0].turns.push(ExportedTurn {
        id: "22222222-2222-4222-8222-222222222222".to_string(),
        source: "client".to_string(),
        started_at: "2020-01-01T00:00:00+00:00".to_string(),
        ended_at: None,
        status: None,
        stop_reason: None,
        error_type: None,
        detail: None,
        refusal: None,
        cancel_reason: None,
        profile: None,
        permission: "workspace".to_string(),
        usage: meka_base::turn::TurnUsage::default(),
    });
    archive.sessions[0].events.push(ExportedEvent {
        at: "2020-01-01T00:00:00Z".to_string(),
        event: meka_base::conversation::Event::CompactBoundary {
            summary: meka_base::conversation::Message::user("summary"),
            replaced_count: 0,
            loaded_tools_snapshot: Default::default(),
            checklist_snapshot: meka_base::checklist::ChecklistState::default(),
            record: meka_base::conversation::CompactionRecord::for_test(),
        },
        turn_id: None,
        copy_of: None,
        said_turn_id: None,
        said_at: None,
        reply: None,
    });
    let whole = serde_json::to_value(&archive).expect("json");
    parse_session_export(whole.to_string().as_bytes()).expect("the whole archive reads");
    for (field, remove) in [
        (
            "permission",
            (|document: &mut serde_json::Value| {
                document["sessions"][0]["turns"][0]
                    .as_object_mut()
                    .and_then(|turn| turn.remove("permission"))
            }) as fn(&mut serde_json::Value) -> Option<serde_json::Value>,
        ),
        ("checkpoint", |document| {
            document["sessions"][0]["events"][0]["event"]["CompactBoundary"]
                .as_object_mut()
                .and_then(|boundary| boundary.remove("checkpoint"))
        }),
        ("written_summary", |document| {
            document["sessions"][0]["events"][0]["event"]["CompactBoundary"]
                .as_object_mut()
                .and_then(|boundary| boundary.remove("written_summary"))
        }),
    ] {
        let mut document = whole.clone();
        assert!(
            remove(&mut document).is_some(),
            "the archive states {field}"
        );
        let refusal = match parse_session_export(document.to_string().as_bytes()) {
            Ok(_) => panic!("an archive without {field} must be refused"),
            Err(error) => error.to_string(),
        };
        assert!(refusal.contains(field), "{refusal}");
    }
}

/// A turn's source is read back typed, so an archive naming one Meka does not know is refused
/// at the door rather than written into a row every listing of the session then fails on.
#[test]
fn an_archive_turn_with_an_unknown_source_is_refused() {
    let profiles = configured(&["work"]);
    let mut archive = archive_on("work");
    archive.sessions[0].turns.push(ExportedTurn {
        id: uuid::Uuid::new_v4().to_string(),
        source: "screen".to_string(),
        started_at: "2020-01-01T00:00:00+00:00".to_string(),
        ended_at: None,
        status: None,
        stop_reason: None,
        error_type: None,
        detail: None,
        refusal: None,
        cancel_reason: None,
        profile: None,
        permission: "read".to_string(),
        usage: meka_base::turn::TurnUsage::default(),
    });
    let message = refusal(plan_import(archive, ImportInstallation {
        selected: None,
        default: Some("work"),
        configured: Some(&profiles),
        projects: Vec::new(),
        ..ImportInstallation::for_test()
    }));
    assert!(message.contains("'screen'"), "{message}");
}

/// A project this installation does not define is refused ahead of any row, as a profile is;
/// the archive names it, so the remedy is to define it.
#[test]
fn an_archive_naming_a_project_this_installation_lacks_is_refused() {
    let profiles = configured(&["work"]);
    let mut archive = archive_on("work");
    archive.sessions[0].project = "movie".to_string();
    let message = refusal(plan_import(archive, ImportInstallation {
        selected: None,
        default: Some("work"),
        configured: Some(&profiles),
        projects: Vec::new(),
        ..ImportInstallation::for_test()
    }));
    assert!(
        message.contains("no project named 'movie'")
            && message.contains("`meka project add movie`"),
        "{message}"
    );
    let mut archive = archive_on("work");
    archive.sessions[0].project = "movie".to_string();
    plan_import(archive, ImportInstallation {
        selected: None,
        default: Some("work"),
        configured: Some(&profiles),
        projects: vec!["movie".to_string()],
        ..ImportInstallation::for_test()
    })
    .expect("a project the store has is planned");
}

/// A stamp that is not RFC 3339 is refused ahead of any row: Meka's own are, every listing
/// reads them back, and `scratchpad_list` cuts one for its column.
#[test]
fn an_archive_stamp_that_is_not_rfc_3339_is_refused() {
    let profiles = configured(&["work"]);
    let mut archive = archive_on("work");
    archive.sessions[0].created_at = "yesterday".to_string();
    let message = refusal(plan_import(archive, ImportInstallation {
        selected: None,
        default: Some("work"),
        configured: Some(&profiles),
        projects: Vec::new(),
        ..ImportInstallation::for_test()
    }));
    assert!(
        message.contains("RFC 3339") && message.contains("created_at"),
        "{message}"
    );
}

/// `--profile` is the explicit act that moves a session: every imported session takes it,
/// whatever the archive recorded, and a flag naming nothing moves nothing.
/// An archive's title goes through the acceptor every door uses: collapsed like a typed one,
/// and refused past the cap rather than planted on a row no `PATCH` could produce.
#[test]
fn an_archived_title_is_accepted_the_way_a_typed_one_is() {
    let profiles = configured(&["work"]);
    let import = |title: &str| {
        let mut archive = archive_on("work");
        archive.sessions[0].title = Some(title.to_string());
        archive.sessions[0].pinned_at = Some("2026-02-02T00:00:00+00:00".to_string());
        plan_import(archive, ImportInstallation {
            selected: None,
            default: Some("work"),
            configured: Some(&profiles),
            projects: Vec::new(),
            ..ImportInstallation::for_test()
        })
    };
    let plan = import("  Research   notes ").expect("a plan");
    assert_eq!(plan.records[0].title.as_deref(), Some("Research notes"));
    assert_eq!(
        plan.records[0].pinned_at.as_deref(),
        Some("2026-02-02T00:00:00+00:00")
    );
    let message = refusal(import(&"x".repeat(201)));
    assert!(message.contains("200 characters"), "{message}");
}

#[test]
fn a_profile_flag_moves_every_imported_session_onto_it() {
    let profiles = configured(&["other"]);
    let plan = plan_import(archive_on("work"), ImportInstallation {
        selected: Some("other"),
        default: None,
        configured: Some(&profiles),
        projects: Vec::new(),
        ..ImportInstallation::for_test()
    })
    .expect("the flag names a configured profile");
    assert!(
        plan.records.iter().all(|record| record.profile == "other"),
        "every session moved onto the selected profile"
    );

    let message = refusal(plan_import(archive_on("work"), ImportInstallation {
        selected: Some("ghost"),
        default: None,
        configured: Some(&profiles),
        projects: Vec::new(),
        ..ImportInstallation::for_test()
    }));
    assert!(message.contains("'ghost'"), "{message}");
}

/// An archive at this build's version whose session names no profile is refused as that, with
/// the flag that moves a session, whatever the default and whether or not there are profiles to
/// hold a name to: such a session ran on no profile where it was exported either, and the default
/// is only the migration module's to give, to a session of an archive from before profiles were
/// recorded. The flag moves it as it moves any.
#[test]
fn an_archive_naming_no_profile_is_refused_whatever_the_default() {
    let profiles = configured(&["other"]);
    for default in [Some("other"), None] {
        for configured in [Some(&profiles), None] {
            let message = refusal(plan_import(archive_on(""), ImportInstallation {
                selected: None,
                default,
                configured,
                projects: Vec::new(),
                ..ImportInstallation::for_test()
            }));
            assert!(
                message.contains("names no profile") && message.contains("--profile"),
                "{default:?}: {message}"
            );
        }
    }
    let plan = plan_import(archive_on(""), ImportInstallation {
        selected: Some("other"),
        default: None,
        configured: Some(&profiles),
        projects: Vec::new(),
        ..ImportInstallation::for_test()
    })
    .expect("the flag moves it");
    assert_eq!(plan.records[0].profile, "other");
}

/// `archive_on("work")` with `sessions` in place of its one session: each a session object
/// holding the fields a test states over those of the archive's own.
fn archive_of(sessions: &[serde_json::Value]) -> SessionExport {
    let mut archive = serde_json::to_value(archive_on("work")).expect("serialize");
    let template = archive["sessions"][0].clone();
    archive["sessions"] = sessions
        .iter()
        .map(|stated| {
            let mut session = template.clone();
            for (field, value) in stated.as_object().expect("a session object") {
                session[field] = value.clone();
            }
            session
        })
        .collect();
    serde_json::from_value(archive).expect("a well-formed archive")
}

const ROOT: &str = "11111111-1111-4111-8111-111111111111";

/// An imported session's level and approvals switch are the importing installation's,
/// whatever the archive recorded: a root takes its level, a sub-agent keeps the lower of the
/// two, and every session takes its approvals switch. A directory it would not take from a
/// client is not recorded.
#[test]
fn an_import_takes_its_level_approvals_and_directories_from_the_installation() {
    let archive = || {
        archive_of(&[
            serde_json::json!({
                "permission": "unrestricted",
                "approvals": false,
                "working_directory": "/refused/project",
                "additional_workspace_directories": ["/taken", "/refused/more"],
            }),
            // A worker whose parent the archive does not carry is a worker still.
            serde_json::json!({
                "id": "orphan", "parent_id": "elsewhere", "permission": "workspace",
                "subagent_spec_json": "{\"permission\":\"unrestricted\"}",
            }),
            // A second root, which recorded less than this installation gives.
            serde_json::json!({"id": "low", "permission": "none"}),
            serde_json::json!({
                "id": "wide", "parent_id": ROOT, "permission": "workspace",
                "working_directory": "/taken",
            }),
            serde_json::json!({"id": "narrow", "parent_id": ROOT, "permission": "none"}),
        ])
    };
    let installation = |permission| ImportInstallation {
        default: Some("work"),
        permission,
        approvals: true,
        accept_directory: |directory| {
            if directory.starts_with("/refused") {
                return Err("is refused".to_string());
            }
            Ok(directory.to_path_buf())
        },
        ..ImportInstallation::for_test()
    };
    use meka_base::permission::Permission;
    let levels = |permission| -> Vec<Permission> {
        plan_import(archive(), installation(permission))
            .expect("plans")
            .records
            .iter()
            .map(|record| record.permission)
            .collect()
    };
    assert_eq!(
        levels(Permission::Read),
        [
            Permission::Read,
            Permission::Read,
            Permission::Read,
            Permission::Read,
            Permission::None
        ],
        "root, orphan, low, wide, narrow"
    );
    assert_eq!(
        levels(Permission::Unrestricted),
        [
            Permission::Unrestricted,
            Permission::Workspace,
            Permission::Unrestricted,
            Permission::Workspace,
            Permission::None
        ],
        "root, orphan, low, wide, narrow"
    );
    let plan = plan_import(archive(), installation(Permission::Read)).expect("plans");
    assert!(
        plan.records.iter().all(|record| record.approvals),
        "every session takes the installation's switch"
    );
    let root = &plan.records[0];
    assert_eq!(root.cwd, None, "a refused directory is not recorded");
    assert_eq!(root.additional_roots, [std::path::PathBuf::from("/taken")]);
    assert_eq!(
        plan.records[3].cwd,
        Some(std::path::PathBuf::from("/taken"))
    );
}

#[test]
fn parents_first_order_orders_parents_before_children() {
    // Given out of order (child, root, middle), each node must land after its parent.
    let nodes = vec![
        ("c".to_string(), Some("b".to_string())),
        ("a".to_string(), None),
        ("b".to_string(), Some("a".to_string())),
    ];
    let order = crate::export::parents_first_order(&nodes).expect("order");
    let position = |id: &str| order.iter().position(|&i| nodes[i].0 == id).unwrap();
    assert!(position("a") < position("b"));
    assert!(position("b") < position("c"));
}

#[test]
fn parents_first_order_treats_external_parent_as_root() {
    // A parent absent from the set (e.g. the exported root was itself a sub-agent) is not an
    // error; the node is ordered as a root.
    let nodes = vec![("only".to_string(), Some("outside".to_string()))];
    assert_eq!(
        crate::export::parents_first_order(&nodes).expect("order"),
        vec![0]
    );
}

/// The exporter writes every key of a turn, `null` where the row holds nothing, so a turn of a
/// current archive that lacks `cancel_reason`, `profile` or `refusal` is no archive this build
/// wrote, and is refused by the key, as a session lacking `profile` is: the migration module
/// gives a turn of an older archive each key it lacks before the reader sees it.
#[test]
fn a_current_archive_s_turn_missing_a_key_the_exporter_writes_is_refused() {
    let written = serde_json::to_value(ExportedTurn::from(meka_base::turn::TurnRecord {
        id: uuid::Uuid::new_v4(),
        source: meka_base::turn::TurnSource::Client,
        started_at: "2020-01-01T00:00:00+00:00".to_string(),
        permission: meka_base::permission::Permission::Read,
        ended_at: Some("2020-01-01T00:00:01+00:00".to_string()),
        status: Some(meka_base::turn::TurnStatus::Succeeded),
        stop_reason: None,
        error: None,
        reason: None,
        profile: None,
        usage: meka_base::turn::TurnUsage::default(),
    }))
    .expect("serialize");
    for field in ["cancel_reason", "profile", "refusal"] {
        assert!(
            written.get(field).is_some_and(serde_json::Value::is_null),
            "the exporter writes `{field}` as null: {written}"
        );
    }
    let mut archive = serde_json::to_value(archive_on("work")).expect("serialize");
    archive["sessions"][0]["turns"] = serde_json::json!([written.clone()]);
    parse_session_export(archive.to_string().as_bytes()).expect("the exporter's own shape reads");
    let mut accepted = Vec::new();
    for field in ["cancel_reason", "profile", "refusal"] {
        let mut lacking = archive.clone();
        lacking["sessions"][0]["turns"][0]
            .as_object_mut()
            .expect("turn")
            .remove(field);
        if parse_session_export(lacking.to_string().as_bytes()).is_ok() {
            accepted.push(field);
        }
    }
    assert!(
        accepted.is_empty(),
        "a current-version archive whose turn lacks {accepted:?} is read rather than refused"
    );
}

/// An archive is read only in the shape this build writes it, at every depth: its sessions,
/// their turns and events, every kind of event, and the record a reply carries.
#[test]
fn every_key_an_archive_writes_is_required() {
    let reply = serde_json::json!({
        "stop": {"reason": "end_turn", "word": "end_turn"},
        "model": "m",
        "profile": "p",
        "usage": {"input_tokens": 1, "output_tokens": 2, "cache_creation_input_tokens": 0,
                  "cache_read_input_tokens": 0},
    });
    let user = serde_json::json!({"role": "user", "content": [{"type": "text", "text": "hi"}]});
    let at = "2020-01-01T00:00:00Z";
    let boundary = serde_json::json!({"CompactBoundary": {
        "summary": {"role": "user", "content": [{"type": "summary", "text": "s"}]},
        "replaced_count": 1,
        "loaded_tools_snapshot": [],
        "checklist_snapshot": {"next_id": 1, "items": []},
        "trigger": "manual",
        "source": "summarizer",
        "memories_written": [],
        "kept_recent": false,
        "checkpoint": [],
        "written_summary": "s",
    }});
    let events = serde_json::json!([
        {"at": at, "event": {"Append": user},
         "turn_id": "33333333-3333-4333-8333-333333333333", "copy_of": null},
        {"at": at,
         "event": {"Append": {"role": "assistant", "content": [{"type": "text", "text": "yo"}]}},
         "turn_id": null, "copy_of": null, "reply": reply},
        {"at": at, "event": {"Append": user}, "turn_id": null, "copy_of": 0,
         "said_turn_id": "33333333-3333-4333-8333-333333333333", "said_at": at},
        {"at": at, "event": boundary, "turn_id": null, "copy_of": null},
        {"at": at, "event": {"Repair": {"replaced_count": 1, "messages": [user]}},
         "turn_id": null, "copy_of": null},
        {"at": at, "event": {"Redact": {"images": [{"from_end": 1, "block": 0, "item": null}]}},
         "turn_id": null, "copy_of": null},
        {"at": at,
         "event": {"CompactionFailed": {"trigger": "manual", "memories_written": [], "error": "e"}},
         "turn_id": null, "copy_of": null},
        {"at": at, "event": "Unsign", "turn_id": null, "copy_of": null},
    ]);
    let turn = serde_json::json!({
        "id": "33333333-3333-4333-8333-333333333333",
        "source": "client",
        "started_at": "2020-01-01T00:00:00Z",
        "ended_at": "2020-01-01T00:00:01Z",
        "status": "failed",
        "stop_reason": "end_turn",
        "error_type": "invalid-body",
        "detail": "d",
        "refusal": {"refusal": "account_login_spent", "account": "a"},
        "cancel_reason": "client",
        "profile": "fallback",
        "permission": "read",
        "usage": {"input_tokens": 1, "output_tokens": 1,
                  "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0},
    });
    let session = serde_json::json!({
        "id": "11111111-1111-4111-8111-111111111111",
        "parent_id": "22222222-2222-4222-8222-222222222222",
        "created_at": "2020-01-01T00:00:00Z",
        "updated_at": "2020-01-01T00:00:00Z",
        "working_directory": "/w",
        "permission": "read",
        "approvals": true,
        "capabilities_json": "{}",
        "additional_workspace_directories": ["/w/x"],
        "subagent_spec_json": "{}",
        "profile": "work",
        "project": "p",
        "title": "t",
        "pinned_at": "2020-01-01T00:00:00Z",
        "stats": meka_base::stats::SessionStatsSnapshot::default(),
        "turns": [turn],
        "events": events,
        "scratchpad_entries": {"notes": "n"},
    });
    let archive: SessionExport = serde_json::from_value(serde_json::json!({
        "format_version": SESSION_EXPORT_FORMAT_VERSION,
        "meka_version": "test",
        "exported_at": "2020-01-01T00:00:00Z",
        "root_session_id": "11111111-1111-4111-8111-111111111111",
        "sessions": [session],
        "blobs": [{"hash": "h", "media_type": "image/png", "data": "AA=="}],
    }))
    .expect("an archive in the shape this build writes");
    assert_eq!(
        meka_base::conversation::testing::keys_a_decode_fills_in(&archive),
        Vec::<String>::new()
    );
}

/// A session's recorded answers are read only whole, every flag their writer writes.
#[test]
fn every_key_a_session_s_answers_write_is_required() {
    let answers = RecordedAnswers {
        supports_reasoning_stream: true,
        supports_permission_prompts: false,
        answers_prompts_on_return: true,
        supports_elicitation: false,
    };
    assert_eq!(
        meka_base::conversation::testing::keys_a_decode_fills_in(&answers),
        Vec::<String>::new()
    );
}

/// An archive's session whose recorded answers lack a flag is refused at import, naming the
/// session, rather than stored for every opening of it to read as a client that declared
/// nothing; whole answers are stored as this build writes them.
#[test]
fn an_archive_s_answers_that_lack_a_flag_are_refused_at_import() {
    let profiles = configured(&["work"]);
    let install = || ImportInstallation {
        selected: None,
        default: None,
        configured: Some(&profiles),
        projects: Vec::new(),
        ..ImportInstallation::for_test()
    };
    let mut archive = archive_on("work");
    archive.sessions[0].capabilities_json =
        Some(r#"{"supports_reasoning_stream":true,"supports_permission_prompts":false}"#.into());
    let message = refusal(plan_import(archive, install()));
    assert!(
        message.contains("11111111-1111-4111-8111-111111111111")
            && message.contains("capabilities_json"),
        "{message}"
    );

    let mut archive = archive_on("work");
    archive.sessions[0].capabilities_json = Some(
        r#"{ "supports_reasoning_stream": true, "supports_permission_prompts": false,
             "answers_prompts_on_return": false, "supports_elicitation": true }"#
            .into(),
    );
    let plan = plan_import(archive, install()).expect("whole answers import");
    assert_eq!(
        plan.records[0].capabilities_json.as_deref(),
        Some(
            r#"{"supports_reasoning_stream":true,"supports_permission_prompts":false,"answers_prompts_on_return":false,"supports_elicitation":true}"#
        )
    );
}
