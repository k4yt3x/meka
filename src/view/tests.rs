use meka_base::turn::{TurnEnding, TurnUsage};
use meka_store::{ForkOverrides, SourceLock, Store, testing::plain_session};

use super::*;

fn summary(cwd: Option<PathBuf>, parent_id: Option<Uuid>) -> SessionSummary {
    SessionSummary {
        id: Uuid::nil(),
        created_at: "2026-01-01T00:00:00Z".to_string(),
        updated_at: "2026-01-02T00:00:00Z".to_string(),
        title: "list the files".to_string(),
        title_set: false,
        cwd,
        permission: Some(Permission::Read),
        approvals: true,
        profile: "work".to_string(),
        project: String::new(),
        capabilities_json: None,
        additional_roots: Vec::new(),
        token_id: None,
        parent_id,
        pinned_at: None,
        last_turn: None,
        turn_count: 0,
        usage: Default::default(),
    }
}

/// The row's view carries exactly the fields both hosts print, under the names the HTTP API
/// documents, and nothing a store reader cannot answer.
#[test]
fn a_session_view_carries_the_row_under_the_documented_names() {
    let parent = Uuid::new_v4();
    let view = SessionView::new(
        &summary(Some(PathBuf::from("/work")), Some(parent)),
        MekaError::sentence,
    );
    let document = serde_json::to_value(&view).expect("serializes");
    let keys: Vec<&str> = document
        .as_object()
        .expect("an object")
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(keys, [
        "id",
        "created_at",
        "updated_at",
        "working_directory",
        "permission",
        "approvals",
        "profile",
        "project",
        "title",
        "parent_id",
        "turn_count",
        "usage"
    ]);
    assert_eq!(document["working_directory"], "/work");
    assert_eq!(document["permission"], "read");
    assert_eq!(document["approvals"], true);
    assert_eq!(document["profile"], "work");
    assert_eq!(document["parent_id"], parent.to_string());
}

/// An optional the row does not carry is left out of the document, never written as `null`.
#[test]
fn a_session_view_omits_what_the_row_does_not_record() {
    let mut view = SessionView::new(&summary(None, None), MekaError::sentence);
    view.permission = None;
    let document = serde_json::to_value(&view).expect("serializes");
    let object = document.as_object().expect("an object");
    for absent in ["working_directory", "permission", "parent_id"] {
        assert!(
            !object.contains_key(absent),
            "{absent} must be omitted rather than null: {document}"
        );
    }
}

/// A profile on an account that is not configured has no backend to report, and the listing
/// and the detail say so the same way: the key is omitted, never sent as `""`.
#[test]
fn a_profile_view_omits_the_backend_of_a_missing_account_however_it_is_built() {
    let profile = ProfileConfig {
        account: "gone".to_string(),
        ..Default::default()
    };
    let from_config = serde_json::to_value(ProfileView::from_config(
        "orphan",
        &profile,
        &BTreeMap::new(),
        false,
    ))
    .expect("json");
    let detail = serde_json::to_value(ProfileDetailView::from_config(
        "orphan",
        &profile,
        &BTreeMap::new(),
        false,
    ))
    .expect("json");
    for document in [&from_config, &detail] {
        assert!(document.get("backend").is_none(), "{document}");
        assert_eq!(document["account"], "gone");
    }
}

/// A gate's command is disclosed only to a reader allowed to see it, and the gate's kind and
/// condition survive either way.
#[test]
fn a_schedule_view_withholds_the_gate_command_unless_told_to_reveal_it() {
    let now = chrono::Utc::now();
    let schedule = Schedule {
        id: "schedule-1".to_string(),
        session_id: Uuid::nil(),
        timing: meka_base::schedule::Timing::parse_every("1h").expect("a timing"),
        prompt: "watch".to_string(),
        gate: Some(meka_base::schedule::Gate {
            probe: meka_base::schedule::GateProbe::Shell {
                command: "curl -s https://example.test".to_string(),
            },
            predicate: meka_base::schedule::GatePredicate::Changed,
            last_output: None,
            permission: Permission::Unrestricted,
        }),
        created_at: now,
        last_fired_at: None,
        next_fire_at: now,
        attempts: 0,
    };
    let hidden = serde_json::to_value(ScheduleView::new(&schedule, false, None)).expect("json");
    assert!(hidden["gate"].get("check").is_none(), "{hidden}");
    assert_eq!(hidden["gate"]["kind"], "shell");
    assert!(hidden.get("last_fired_at").is_none(), "{hidden}");
    assert!(hidden.get("withheld").is_none(), "{hidden}");
    let shown = serde_json::to_value(ScheduleView::new(&schedule, true, None)).expect("json");
    assert_eq!(shown["gate"]["check"], "curl -s https://example.test");
}

/// A turn a fallback served says so on its row, in its archive form, and on a fork's copy;
/// one the session's own profile served says nothing.
#[tokio::test]
async fn a_turn_records_the_profile_that_served_it() {
    let store = Store::for_test().await;
    let id = plain_session(&store, "words").await;
    let turn = Uuid::new_v4();
    store
        .turn_store()
        .open_turn(
            id,
            turn,
            meka_base::turn::TurnSource::Client,
            meka_base::permission::Permission::Read,
            "2026-10-17T10:00:00+00:00",
        )
        .await
        .expect("open");
    store
        .turn_store()
        .close_turn(
            turn,
            &TurnEnding::succeeded(
                meka_base::conversation::StopReason::EndTurn,
                TurnUsage::default(),
            )
            .served_by(Some("backup".to_string())),
        )
        .await
        .expect("close");
    let own = Uuid::new_v4();
    store
        .turn_store()
        .open_turn(
            id,
            own,
            meka_base::turn::TurnSource::Client,
            meka_base::permission::Permission::Read,
            "2026-10-17T10:01:00+00:00",
        )
        .await
        .expect("open");
    store
        .turn_store()
        .close_turn(
            own,
            &TurnEnding::succeeded(
                meka_base::conversation::StopReason::EndTurn,
                TurnUsage::default(),
            ),
        )
        .await
        .expect("close");
    let record = store
        .turn_store()
        .get_turn(id, turn)
        .await
        .expect("get")
        .expect("the row");
    assert_eq!(record.profile.as_deref(), Some("backup"));
    let view = |record| crate::view::TurnView::new(record, MekaError::sentence);
    let json = serde_json::to_value(view(&record)).expect("json");
    assert_eq!(json["profile"], "backup");
    let own_record = store
        .turn_store()
        .get_turn(id, own)
        .await
        .expect("get")
        .expect("the row");
    assert_eq!(own_record.profile, None);
    assert!(
        serde_json::to_value(view(&own_record))
            .expect("json")
            .get("profile")
            .is_none(),
        "absent, not null, on a turn the session's profile served"
    );
    assert_eq!(
        meka_store::export::ExportedTurn::from(record)
            .profile
            .as_deref(),
        Some("backup")
    );

    let (forked, _lock) = store
        .fork_session_locked(id, ForkOverrides::default(), SourceLock::Probe)
        .await
        .expect("fork")
        .expect("the source exists");
    let copied = store
        .turn_store()
        .load_turns(forked.id)
        .await
        .expect("turns");
    assert_eq!(copied[0].profile.as_deref(), Some("backup"));
    assert_eq!(copied[1].profile, None);
}
