use meka_base::turn::{TurnEnding, TurnStatus, TurnUsage};

use super::*;
use crate::testing::plain_session;

/// The log is read in pages from its end: a page from the end holds the last rows, and the page
/// below it continues where it left off.
#[tokio::test]
async fn the_log_is_read_in_pages_from_its_end() {
    let store = Store::for_test().await;
    let id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create");
    for n in 1..=7 {
        store
            .save_event(
                id,
                &meka_base::conversation::Event::Append(meka_base::conversation::Message::user(
                    format!("message {n}"),
                )),
                None,
            )
            .await
            .expect("seed");
    }
    let words = |page: &[LogRow]| -> Vec<String> {
        page.iter()
            .map(|row| match &row.event {
                meka_base::conversation::Event::Append(message) => {
                    message.text_content().to_string()
                }
                other => format!("{other:?}"),
            })
            .collect()
    };
    let last = store.log_page_before(id, None, 3).await.expect("page");
    assert_eq!(words(&last), vec!["message 5", "message 6", "message 7"]);
    let floor = last[0].id;
    let older = store
        .log_page_before(id, Some(floor), 3)
        .await
        .expect("page");
    assert_eq!(words(&older), vec!["message 2", "message 3", "message 4"]);
    let oldest = store
        .log_page_before(id, Some(older[0].id), 3)
        .await
        .expect("page");
    assert_eq!(words(&oldest), vec!["message 1"]);
    let end = store.last_log_row(id).await.expect("end").expect("rows");
    assert_eq!(end, last[2].id);
    assert!(
        store
            .last_log_row(Uuid::new_v4())
            .await
            .expect("read")
            .is_none(),
        "a session with no rows has no end"
    );
}

async fn row(store: &Store, id: Uuid) -> SessionSummary {
    store
        .session_info(id)
        .await
        .expect("read")
        .expect("the row exists")
}

/// A turn is a row from the moment it begins, every message it adds names it, and the row
/// says how it ended once it has, from the listing and the summary alike. A row is named by
/// its writer, not by the table: a repair written between turns names none even while a turn
/// a dead process left open is still on the table. A failure is stored under its catalog type
/// and Meka's sentence, never under the provider's text.
#[tokio::test]
async fn a_turn_is_a_row_its_messages_name() {
    use meka_base::conversation::{Event, Message};
    let store = Store::for_test().await;
    let id = plain_session(&store, "words").await;
    assert_eq!(row(&store, id).await.last_turn, None);

    let first = Uuid::new_v4();
    store
        .turn_store()
        .open_turn(
            id,
            first,
            meka_base::turn::TurnSource::Client,
            meka_base::permission::Permission::Read,
            "2026-10-06T10:00:00+00:00",
        )
        .await
        .expect("open");
    store
        .save_event(id, &Event::Append(Message::user("ask")), Some(first))
        .await
        .expect("save");
    let open = row(&store, id).await.last_turn.expect("a turn has begun");
    assert_eq!(open.id, first);
    assert_eq!(open.source, meka_base::turn::TurnSource::Client);
    assert_eq!(
        (open.ended_at, open.status),
        (None, None),
        "begun, not ended"
    );

    let usage = TurnUsage {
        input_tokens: 10,
        output_tokens: 5,
        cache_creation_input_tokens: 0,
        cache_read_input_tokens: 4,
    };
    store
        .turn_store()
        .close_turn(
            first,
            &TurnEnding::succeeded(meka_base::conversation::StopReason::MaxTokens, usage),
        )
        .await
        .expect("close");
    store
        .save_event(id, &Event::Append(Message::user("after")), None)
        .await
        .expect("save");
    let ended = row(&store, id).await.last_turn.expect("recorded");
    assert_eq!(ended.status, Some(TurnStatus::Succeeded));
    assert_eq!(
        ended.stop_reason,
        Some(meka_base::conversation::StopReason::MaxTokens)
    );
    assert_eq!(ended.usage, usage);
    assert!(ended.ended_at.is_some());

    let stamps: Vec<Option<Uuid>> = store
        .load_events_with_timestamps(id)
        .await
        .expect("load")
        .into_iter()
        .map(|(stamp, _)| stamp.turn_id)
        .collect();
    assert_eq!(
        stamps,
        vec![None, Some(first), None],
        "a row names the turn its writer named, and none otherwise"
    );

    let second = Uuid::new_v4();
    store
        .turn_store()
        .open_turn(
            id,
            second,
            meka_base::turn::TurnSource::Schedule,
            meka_base::permission::Permission::Read,
            "2026-10-06T11:00:00+00:00",
        )
        .await
        .expect("open");
    // Written between turns while `second` is open and unended, as a rewind's repair is
    // after a crash: it names none, since the writer is the one who knows.
    store
        .save_event(id, &Event::Append(Message::user("repair")), None)
        .await
        .expect("save");
    let last = store
        .load_events_with_timestamps(id)
        .await
        .expect("load")
        .pop()
        .expect("the repair");
    assert_eq!(
        last.0.turn_id, None,
        "an open turn on the table does not claim a row its writer did not give it"
    );
    let upstream = "{\"error\":{\"account_uuid\":\"acct-0f3c\"}}".to_string();
    store
        .turn_store()
        .close_turn(
            second,
            &TurnEnding::failed(&MekaError::Provider(upstream), TurnUsage::default()),
        )
        .await
        .expect("close");
    let (turns, next) = store
        .turn_store()
        .list_turns(id, 10, None)
        .await
        .expect("list");
    assert_eq!(next, None);
    let ids: Vec<Uuid> = turns.iter().map(|turn| turn.id).collect();
    assert_eq!(ids, vec![second, first], "newest first");
    let error = turns[0].error.as_ref().expect("a failure names its error");
    assert_eq!(error.kind.type_uri(), "https://meka.bot/errors/provider");
    let detail = error.failure.sentence(MekaError::sentence);
    assert!(
        !detail.contains("acct-0f3c"),
        "the provider's text never reaches the row: {detail}"
    );
    let (page, next) = store
        .turn_store()
        .list_turns(id, 1, None)
        .await
        .expect("list");
    assert_eq!(page[0].id, second);
    assert_eq!(next, Some(second), "more remain, from before this one");
    let (page, next) = store
        .turn_store()
        .list_turns(id, 1, next)
        .await
        .expect("list");
    assert_eq!((page[0].id, next), (first, None));

    let (listed, _) = store
        .list_sessions(10, None, &SessionFilter::default())
        .await
        .expect("list");
    let listed = listed
        .iter()
        .find(|session| session.id == id)
        .expect("listed");
    assert_eq!(
        listed.last_turn.as_ref().map(|turn| turn.id),
        Some(second),
        "the listing reads the same latest row"
    );
}

/// A page of turns asked from before a turn the session does not have (one swept since the last
/// page, another session's, or none at all) is refused by that turn's id, never answered as the
/// end of the turns.
#[tokio::test]
async fn a_page_of_turns_before_a_turn_the_session_does_not_have_is_refused() {
    let store = Store::for_test().await;
    let id = plain_session(&store, "pages").await;
    let other = plain_session(&store, "another session").await;
    let mut started = Vec::new();
    for (session, hour) in [(id, 10), (id, 11), (id, 12), (other, 13)] {
        let turn = Uuid::new_v4();
        store
            .turn_store()
            .open_turn(
                session,
                turn,
                meka_base::turn::TurnSource::Client,
                meka_base::permission::Permission::Read,
                &format!("2026-10-06T{hour}:00:00+00:00"),
            )
            .await
            .expect("open");
        started.push(turn);
    }
    let (_, next) = store
        .turn_store()
        .list_turns(id, 2, None)
        .await
        .expect("list");
    assert_eq!(next, Some(started[1]));

    for cursor in [Uuid::new_v4(), started[3]] {
        let outcome = store.turn_store().list_turns(id, 2, Some(cursor)).await;
        assert!(
            matches!(outcome, Err(MekaError::TurnNotFound { turn }) if turn == cursor),
            "{outcome:?}"
        );
    }
}

/// A turn whose `source` or `permission` this build cannot read costs its session the latest turn
/// a listing shows, and nothing more: the listing, the session's record and its opening read on,
/// while the turn asked for by its id is refused.
#[tokio::test]
async fn a_turn_row_this_build_cannot_read_costs_the_listing_only_its_latest_turn() {
    let store = Store::for_test().await;
    let damaged = plain_session(&store, "damaged").await;
    let whole = plain_session(&store, "whole").await;
    let mut turns = Vec::new();
    for session in [damaged, whole] {
        let turn = Uuid::new_v4();
        store
            .turn_store()
            .open_turn(
                session,
                turn,
                meka_base::turn::TurnSource::Client,
                meka_base::permission::Permission::Read,
                "2026-10-06T10:00:00+00:00",
            )
            .await
            .expect("open");
        turns.push(turn);
    }
    for column in ["source", "permission"] {
        store
            .run_sql_for_test(&format!(
                "UPDATE turns SET source = 'client', permission = 'read'; \
                 UPDATE turns SET {column} = 'hand-edited' WHERE id = '{}'",
                turns[0]
            ))
            .await;

        let (listed, _) = store
            .list_sessions(10, None, &SessionFilter::default())
            .await
            .expect("the listing reads");
        let last_turn = |id: Uuid| {
            listed
                .iter()
                .find(|session| session.id == id)
                .map(|session| session.last_turn.as_ref().map(|turn| turn.id))
        };
        assert_eq!(last_turn(damaged), Some(None), "{column}");
        assert_eq!(last_turn(whole), Some(Some(turns[1])), "{column}");
        let record = store
            .session_info(damaged)
            .await
            .expect("the record reads")
            .expect("the session");
        assert!(record.last_turn.is_none(), "{column}");
        assert!(
            store
                .turn_store()
                .get_turn(damaged, turns[0])
                .await
                .is_err(),
            "{column}"
        );
    }
}

/// A fork keeps the turns its copied messages name, under ids of its own, and a row that
/// named no turn still names none in the copy, even with the source's turn left open.
/// A canceled turn's row says why, the lookup by id answers it for its own session alone, and
/// an archive carries the word.
#[tokio::test]
async fn a_canceled_turn_s_row_says_why() {
    use meka_base::turn::CancelReason;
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
            &TurnEnding::canceled(TurnUsage::default(), CancelReason::Abandoned),
        )
        .await
        .expect("close");
    let record = store
        .turn_store()
        .get_turn(id, turn)
        .await
        .expect("get")
        .expect("the row");
    assert_eq!(record.status, Some(TurnStatus::Canceled));
    assert_eq!(record.reason, Some(CancelReason::Abandoned));
    assert!(
        store
            .turn_store()
            .get_turn(id, Uuid::new_v4())
            .await
            .expect("get")
            .is_none()
    );
    let other = plain_session(&store, "other").await;
    assert!(
        store
            .turn_store()
            .get_turn(other, turn)
            .await
            .expect("get")
            .is_none(),
        "a turn is its session's"
    );
    let exported = super::export::ExportedTurn::from(record);
    assert_eq!(exported.cancel_reason.as_deref(), Some("abandoned"));
}

/// A fork holds the conversation that called the source's tools, so it names them too.
#[tokio::test]
async fn a_fork_names_the_tools_its_source_called() {
    let store = Store::for_test().await;
    let id = plain_session(&store, "words").await;
    let stats = meka_base::stats::SessionStatsSnapshot {
        tools_used: vec![meka_base::stats::ToolUsed {
            name: "mcp__kv__fetch".to_string(),
            mcp: true,
        }],
        ..Default::default()
    };
    store.save_session_stats(id, &stats).await.expect("save");
    let (forked, _lock) = store
        .fork_session_locked(id, ForkOverrides::default(), SourceLock::Probe, |_| {})
        .await
        .expect("fork")
        .expect("the source exists");
    let copied = store.load_session_stats(forked).await.expect("load");
    assert_eq!(copied.tools_used, stats.tools_used);
}

#[tokio::test]
async fn a_fork_copies_the_turns_its_messages_name() {
    use meka_base::conversation::{Event, Message};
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
            "2026-10-06T10:00:00+00:00",
        )
        .await
        .expect("open");
    store
        .save_event(
            id,
            &Event::Append(Message::assistant_text("answer")),
            Some(turn),
        )
        .await
        .expect("save");
    store
        .save_event(id, &Event::Append(Message::user("repair")), None)
        .await
        .expect("save");

    let (forked, _lock) = store
        .fork_session_locked(id, ForkOverrides::default(), SourceLock::Probe, |_| {})
        .await
        .expect("fork")
        .expect("the source exists");
    let copied = row(&store, forked)
        .await
        .last_turn
        .expect("the copy has the turn");
    assert_ne!(copied.id, turn, "under an id of its own");
    assert_eq!(copied.status, None, "copied as it was: open");
    let stamps: Vec<Option<Uuid>> = store
        .load_events_with_timestamps(forked)
        .await
        .expect("load")
        .into_iter()
        .map(|(stamp, _)| stamp.turn_id)
        .collect();
    assert_eq!(stamps, vec![None, Some(copied.id), None]);
}

/// A fork copies a turn's ending whole, the reason a canceled one stopped included.
#[tokio::test]
async fn a_fork_copies_why_a_turn_was_canceled() {
    use meka_base::turn::CancelReason;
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
            &TurnEnding::canceled(TurnUsage::default(), CancelReason::Abandoned),
        )
        .await
        .expect("close");
    let (forked, _lock) = store
        .fork_session_locked(id, ForkOverrides::default(), SourceLock::Probe, |_| {})
        .await
        .expect("fork")
        .expect("the source exists");
    let copied = store.turn_store().load_turns(forked).await.expect("turns");
    assert_eq!(copied.len(), 1);
    assert_eq!(copied[0].status, Some(TurnStatus::Canceled));
    assert_eq!(copied[0].reason, Some(CancelReason::Abandoned));
}

/// A turn's level travels with it through every door that copies a turn: a fork, an export
/// and an import. Opened at a level other than `read`, which a backfill falls back to.
#[tokio::test]
async fn a_turn_s_level_travels_through_a_fork_an_export_and_an_import() {
    use meka_base::permission::Permission;
    let store = Store::for_test().await;
    let id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create_session");
    store
        .turn_store()
        .open_turn(
            id,
            Uuid::new_v4(),
            meka_base::turn::TurnSource::Client,
            Permission::Workspace,
            "2026-10-17T10:00:00+00:00",
        )
        .await
        .expect("open");
    let levels = |turns: Vec<meka_base::turn::TurnRecord>| -> Vec<Permission> {
        turns.into_iter().map(|turn| turn.permission).collect()
    };
    let (forked, _lock) = store
        .fork_session_locked(id, ForkOverrides::default(), SourceLock::Probe, |_| {})
        .await
        .expect("fork")
        .expect("the source exists");
    assert_eq!(
        levels(store.turn_store().load_turns(forked).await.expect("turns")),
        [Permission::Workspace]
    );
    let archive = crate::export::build_session_export(&store, id)
        .await
        .expect("export");
    assert_eq!(archive.sessions[0].turns[0].permission, "workspace");
    let plan = crate::export::plan_import(archive, crate::export::ImportInstallation {
        selected: None,
        default: None,
        configured: None,
        projects: Vec::new(),
        ..crate::export::ImportInstallation::for_test()
    })
    .expect("plans");
    let imported = plan.root_new_id;
    store
        .import_sessions(plan.records, plan.blobs)
        .await
        .expect("import");
    assert_eq!(
        levels(
            store
                .turn_store()
                .load_turns(imported)
                .await
                .expect("turns")
        ),
        [Permission::Workspace]
    );
}

/// A turn that failed on a spent login keeps its refusal through every door that copies a
/// turn: its row, a fork, an archive's JSON and an import.
#[tokio::test]
async fn a_failed_turn_s_refusal_travels_through_its_row_a_fork_an_export_and_an_import() {
    use meka_base::error::{RecordedFailure, RecordedRefusal};
    let store = Store::for_test().await;
    let id = plain_session(&store, "words").await;
    let turn = Uuid::new_v4();
    store
        .turn_store()
        .open_turn(
            id,
            turn,
            meka_base::turn::TurnSource::Client,
            Permission::Read,
            "2026-11-13T10:00:00+00:00",
        )
        .await
        .expect("open");
    let spent = MekaError::AccountLoginSpent {
        account: "sub".to_string(),
        message: "refresh token expired".to_string(),
    };
    store
        .turn_store()
        .close_turn(turn, &TurnEnding::failed(&spent, TurnUsage::default()))
        .await
        .expect("close");
    let failures = async |session| -> Vec<Option<RecordedFailure>> {
        store
            .turn_store()
            .load_turns(session)
            .await
            .expect("turns")
            .into_iter()
            .map(|turn| turn.error.map(|error| error.failure))
            .collect()
    };
    let recorded = [Some(RecordedFailure::Refusal(
        RecordedRefusal::AccountLoginSpent {
            account: "sub".to_string(),
        },
    ))];
    assert_eq!(failures(id).await, recorded);
    let (forked, _lock) = store
        .fork_session_locked(id, ForkOverrides::default(), SourceLock::Probe, |_| {})
        .await
        .expect("fork")
        .expect("the source exists");
    assert_eq!(failures(forked).await, recorded);
    let archive = crate::export::build_session_export(&store, id)
        .await
        .expect("export");
    let archive =
        crate::export::parse_session_export(&serde_json::to_vec(&archive).expect("serializes"))
            .expect("parses");
    let plan = crate::export::plan_import(archive, crate::export::ImportInstallation {
        selected: None,
        default: None,
        configured: None,
        projects: Vec::new(),
        ..crate::export::ImportInstallation::for_test()
    })
    .expect("plans");
    let imported = plan.root_new_id;
    store
        .import_sessions(plan.records, plan.blobs)
        .await
        .expect("import");
    assert_eq!(failures(imported).await, recorded);
}

/// Every filter narrows the one listing, and they compose.
#[tokio::test]
async fn the_listing_filters_by_profile_pin_and_time() {
    let store = Store::for_test().await;
    let before = chrono::Utc::now();
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    let work = plain_session(&store, "work").await;
    let other = store
        .create_session(None, "other-profile".to_string())
        .await
        .expect("create");
    store
        .update_session(work, SessionPatch {
            pinned: Some(true),
            ..Default::default()
        })
        .await
        .expect("pin");
    let ids = |rows: Vec<SessionSummary>| rows.iter().map(|row| row.id).collect::<Vec<_>>();

    let (rows, _) = store
        .list_sessions(10, None, &SessionFilter {
            profile: Some("other-profile".to_string()),
            ..Default::default()
        })
        .await
        .expect("list");
    assert_eq!(ids(rows), vec![other]);
    let (rows, _) = store
        .list_sessions(10, None, &SessionFilter {
            pinned: Some(true),
            ..Default::default()
        })
        .await
        .expect("list");
    assert_eq!(ids(rows), vec![work]);
    let (rows, _) = store
        .list_sessions(10, None, &SessionFilter {
            pinned: Some(false),
            ..Default::default()
        })
        .await
        .expect("list");
    assert_eq!(ids(rows), vec![other]);
    let (rows, _) = store
        .list_sessions(10, None, &SessionFilter {
            updated_since: Some(before),
            ..Default::default()
        })
        .await
        .expect("list");
    assert_eq!(rows.len(), 2, "both were made after the mark");
    let (rows, _) = store
        .list_sessions(10, None, &SessionFilter {
            updated_since: Some(chrono::Utc::now() + chrono::Duration::hours(1)),
            ..Default::default()
        })
        .await
        .expect("list");
    assert!(rows.is_empty(), "nothing has changed since the future");
    let (rows, _) = store
        .list_sessions(10, None, &SessionFilter {
            pinned: Some(true),
            profile: Some("other-profile".to_string()),
            ..Default::default()
        })
        .await
        .expect("list");
    assert!(rows.is_empty(), "the filters compose");
}

/// `parent` lists a session's direct children and nothing else, and names sub-agents by
/// definition, so the root-only default does not hide them.
#[tokio::test]
async fn the_listing_filters_by_parent() {
    let store = Store::for_test().await;
    let parent = plain_session(&store, "parent").await;
    let other = plain_session(&store, "other").await;
    let (child, _lock) = store
        .create_child_session_for_test(
            parent,
            None,
            Vec::new(),
            None,
            "read".to_string(),
            "test-profile".to_string(),
        )
        .await
        .expect("spawn");
    let (grandchild, _lock) = store
        .create_child_session_for_test(
            child,
            None,
            Vec::new(),
            None,
            "read".to_string(),
            "test-profile".to_string(),
        )
        .await
        .expect("spawn");

    let (children, _) = store
        .list_sessions(10, None, &SessionFilter {
            parent: Some(parent),
            ..Default::default()
        })
        .await
        .expect("list");
    let ids: Vec<Uuid> = children.iter().map(|session| session.id).collect();
    assert_eq!(ids, vec![child], "direct children only: {ids:?}");
    let (none, _) = store
        .list_sessions(10, None, &SessionFilter {
            parent: Some(grandchild),
            ..Default::default()
        })
        .await
        .expect("list");
    assert!(none.is_empty());
    let (none, _) = store
        .list_sessions(10, None, &SessionFilter {
            parent: Some(other),
            ..Default::default()
        })
        .await
        .expect("list");
    assert!(none.is_empty());
}

/// A title someone set is the label every reader shows; cleared, the first words are again.
#[tokio::test]
async fn a_set_title_labels_the_session_and_an_empty_one_clears_it() {
    let store = Store::for_test().await;
    let id = plain_session(&store, "first words here").await;
    assert_eq!(row(&store, id).await.title, "first words here");

    store
        .update_session(id, SessionPatch {
            title: Some(normalize_title("  Research   notes ").expect("a title")),
            ..Default::default()
        })
        .await
        .expect("title");
    assert_eq!(row(&store, id).await.title, "Research notes");
    let (listed, _) = store
        .list_sessions(10, None, &SessionFilter::default())
        .await
        .expect("list");
    assert_eq!(
        listed[0].title, "Research notes",
        "the listing reads the same label"
    );
    assert_eq!(
        store.load_session_tree(id).await.expect("tree")[0]
            .title
            .as_deref(),
        Some("Research notes"),
        "and an export carries the set title, not the effective one"
    );

    store
        .update_session(id, SessionPatch {
            title: Some(None),
            ..Default::default()
        })
        .await
        .expect("clear");
    assert_eq!(row(&store, id).await.title, "first words here");
}

/// Whitespace runs collapse, nothing is a clear, and past the cap the title is refused rather
/// than cut.
#[test]
fn a_title_is_one_line_or_nothing_and_never_over_the_cap() {
    assert_eq!(
        normalize_title(" a \n  b\tc ").expect("a title"),
        Some("a b c".to_string())
    );
    assert_eq!(
        normalize_title("red\u{1b}[31m alert\u{7}").expect("a title"),
        Some("red[31m alert".to_string()),
        "an escape is dropped, not obeyed by the next terminal that prints the title"
    );
    assert_eq!(normalize_title(" \n ").expect("a clear"), None);
    assert!(normalize_title(&"x".repeat(TITLE_MAX_CHARS)).is_ok());
    assert!(matches!(
        normalize_title(&"x".repeat(TITLE_MAX_CHARS + 1)),
        Err(MekaError::Usage(_))
    ));
}

/// A title derived from a long first prompt is one a user may set: the doors that set a title
/// accept it as it reads.
#[tokio::test]
async fn a_derived_title_can_be_set_as_it_reads() {
    let store = Store::for_test().await;
    let id = plain_session(&store, &"x".repeat(TITLE_MAX_CHARS + 50)).await;
    let derived = row(&store, id).await.title;
    assert!(derived.ends_with('…'), "{derived:?}");
    assert_eq!(
        normalize_title(&derived).expect("a derived title is within the cap"),
        Some(derived)
    );
}

/// The listing's order and `meka -c` key on `updated_at`, so a label or a pin must not touch
/// it, while a field the session runs as still does.
#[tokio::test]
async fn a_title_or_a_pin_leaves_updated_at_where_it_was() {
    let store = Store::for_test().await;
    let id = plain_session(&store, "words").await;
    let old = "2020-01-01T00:00:00+00:00";
    store
        .set_session_updated_at_for_test(id, old)
        .await
        .expect("backdate");

    store
        .update_session(id, SessionPatch {
            title: Some(Some("a label".to_string())),
            pinned: Some(true),
            ..Default::default()
        })
        .await
        .expect("label and pin");
    let labeled = row(&store, id).await;
    assert_eq!(labeled.updated_at, old);
    assert!(labeled.pinned_at.is_some());

    store
        .update_session(id, SessionPatch {
            pinned: Some(false),
            ..Default::default()
        })
        .await
        .expect("unpin");
    let unpinned = row(&store, id).await;
    assert_eq!(unpinned.updated_at, old);
    assert_eq!(unpinned.pinned_at, None);

    store
        .update_session(id, SessionPatch {
            approvals: Some(true),
            ..Default::default()
        })
        .await
        .expect("move");
    assert_ne!(row(&store, id).await.updated_at, old);
}

/// Pinned first, newest pin on top, the rest by recency; a page cursor walks that same order;
/// re-pinning keeps a pin's place.
#[tokio::test]
async fn pinned_sessions_list_first_newest_pin_on_top_and_page_in_that_order() {
    let store = Store::for_test().await;
    let mut ids = Vec::new();
    for day in 1..=4 {
        let id = plain_session(&store, "words").await;
        store
            .set_session_updated_at_for_test(id, &format!("2026-01-0{day}T00:00:00+00:00"))
            .await
            .expect("backdate");
        ids.push(id);
    }
    for (id, pinned_at) in [
        (ids[0], "2026-03-01T00:00:00+00:00"),
        (ids[1], "2026-03-02T00:00:00+00:00"),
    ] {
        store
            .update_session(id, SessionPatch {
                pinned: Some(true),
                ..Default::default()
            })
            .await
            .expect("pin");
        store
            .run_sql_for_test(&format!(
                "UPDATE sessions SET pinned_at = '{pinned_at}' WHERE id = '{id}'"
            ))
            .await;
    }
    let expected = vec![ids[1], ids[0], ids[3], ids[2]];

    let (listed, next) = store
        .list_sessions(10, None, &SessionFilter::default())
        .await
        .expect("list");
    assert_eq!(
        listed.iter().map(|row| row.id).collect::<Vec<_>>(),
        expected
    );
    assert!(next.is_none());

    let mut paged = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let (page, next) = store
            .list_sessions(1, cursor.as_deref(), &SessionFilter::default())
            .await
            .expect("page");
        paged.extend(page.iter().map(|row| row.id));
        match next {
            Some(token) => cursor = Some(token),
            None => break,
        }
    }
    assert_eq!(paged, expected, "one row per page, in the listing's order");

    store
        .update_session(ids[0], SessionPatch {
            pinned: Some(true),
            ..Default::default()
        })
        .await
        .expect("re-pin");
    assert_eq!(
        row(&store, ids[0]).await.pinned_at.as_deref(),
        Some("2026-03-01T00:00:00+00:00"),
        "pinning a pinned session keeps its time"
    );
}

/// An idle server's delete takes what the retention sweep would and spares what it spares: a
/// pinned root stays, an unpinned one goes.
#[tokio::test]
async fn an_idle_delete_spares_a_pinned_session() {
    let store = Store::for_test().await;
    let pinned = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create");
    store
        .update_session(pinned, SessionPatch {
            pinned: Some(true),
            ..Default::default()
        })
        .await
        .expect("pin");
    let plain = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create");
    assert!(
        !store
            .delete_session_if_expirable(pinned)
            .await
            .expect("delete")
    );
    assert!(store.session_info(pinned).await.expect("read").is_some());
    assert!(
        store
            .delete_session_if_expirable(plain)
            .await
            .expect("delete")
    );
    assert!(store.session_info(plain).await.expect("read").is_none());
}

/// A pin is a keep: the sweep leaves a pinned session alone whatever its age, and the parent
/// chain of a pinned sub-agent session with it, since the cascade would take the child; only
/// `--all` takes them.
#[tokio::test]
async fn the_retention_sweep_spares_a_pinned_session_and_the_parents_of_one() {
    let store = Store::for_test().await;
    let pinned = plain_session(&store, "kept").await;
    let plain = plain_session(&store, "swept").await;
    let root = plain_session(&store, "kept for its child").await;
    let child = plain_session(&store, "a pinned sub-agent session").await;
    store.mark_spawned_for_test(child, root).await;
    let old = (chrono::Utc::now() - chrono::TimeDelta::days(100)).to_rfc3339();
    for id in [pinned, plain, root, child] {
        store
            .set_session_updated_at_for_test(id, &old)
            .await
            .expect("backdate");
    }
    for id in [pinned, child] {
        store
            .update_session(id, SessionPatch {
                pinned: Some(true),
                ..Default::default()
            })
            .await
            .expect("pin");
    }

    let sweep = store
        .delete_expired_sessions(std::time::Duration::from_secs(30 * 86_400))
        .await
        .expect("sweep");
    assert_eq!(sweep.deleted, 1);
    assert!(store.session_exists(pinned).await.expect("exists"));
    assert!(store.session_exists(root).await.expect("exists"));
    assert!(store.session_exists(child).await.expect("exists"));
    assert!(!store.session_exists(plain).await.expect("exists"));

    let all = store.delete_all_sessions().await.expect("delete all");
    assert_eq!(
        all.deleted, 2,
        "`--all` means every session, pinned included; the child goes with its root and is \
             not counted twice"
    );
    assert!(!store.session_exists(child).await.expect("exists"));
}

/// A read that drops a call a crash left unanswered writes nothing and answers the drop for its
/// caller to write; written, the store replays the view memory holds, each message still the row
/// and turn it was said in, the history keeps the call where it was said, and a second read finds
/// nothing to drop.
#[tokio::test]
async fn a_read_answers_the_drop_of_a_call_a_crash_left_unanswered_for_its_caller_to_write() {
    use meka_base::conversation::{ContentBlock, Event, Message, Role};
    let store = Store::for_test().await;
    let id = plain_session(&store, "seed").await;
    let (crashed, next) = (Uuid::new_v4(), Uuid::new_v4());
    let orphan = Message {
        role: Role::Assistant,
        content: vec![ContentBlock::ToolUse {
            id: "call-1".to_string(),
            name: "shell_execute".to_string(),
            input: serde_json::json!({"command": "true"}),
            unparsed: None,
            provider_fields: None,
        }],
        provider_fields: None,
    };
    for (turn, message) in [
        (crashed, Message::user("run it")),
        (crashed, orphan),
        (next, Message::user("again")),
        (next, Message::assistant_text("Done.")),
    ] {
        store
            .save_event(id, &Event::Append(message), Some(turn))
            .await
            .expect("save");
    }
    let rows = store.load_events(id).await.expect("rows").len();
    let loaded = store.load_conversation(id).await.expect("resume");
    let resumed = loaded.conversation;
    let texts = |messages: &[Message]| -> Vec<String> {
        messages.iter().map(Message::text_content).collect()
    };
    assert_eq!(texts(resumed.as_slice()), [
        "seed", "run it", "again", "Done."
    ]);
    assert_eq!(
        store.load_events(id).await.expect("rows").len(),
        rows,
        "the read writes nothing"
    );
    let repair = loaded.repair.expect("the drop, for the caller to write");
    store
        .save_event(id, &repair, None)
        .await
        .expect("the caller writes it");

    let stored = meka_base::conversation::materialize_annotated(
        &store
            .load_view_events_with_stamps(id)
            .await
            .expect("the view"),
    );
    assert_eq!(
        stored.messages,
        resumed.as_slice(),
        "the store replays memory's view"
    );
    let turns: Vec<Option<Uuid>> = stored.stamps.iter().map(|stamp| stamp.turn_id).collect();
    assert_eq!(turns, [None, Some(crashed), Some(next), Some(next)]);

    assert!(
        store
            .load_conversation(id)
            .await
            .expect("a second resume")
            .repair
            .is_none(),
        "nothing more to drop"
    );
    let history = store
        .history_page(id, HistoryEdge::Before(None), 100)
        .await
        .expect("the history");
    assert!(
        history.entries.iter().any(|entry| matches!(
            &entry.kind,
            HistoryKind::Message { message, .. } if message.role == Role::Assistant
                && message.text_content().is_empty()
        )),
        "the call stays where it was said: {history:?}"
    );
}

/// A message a rewind took back is no match: a session whose only match it was is no result,
/// and one whose best match it was points at its next best instead.
#[tokio::test]
async fn session_search_passes_over_what_a_rewind_took() {
    use meka_base::conversation::{Conversation, Event, Message};
    let store = Store::for_test().await;
    let gone = plain_session(&store, "nothing to see").await;
    let kept = plain_session(&store, "a zephyrine note").await;
    for id in [gone, kept] {
        let turn = Uuid::new_v4();
        for event in [
            Event::Append(Message::user("zephyrine zephyrine zephyrine")),
            Event::Append(Message::assistant_text("Noted.")),
        ] {
            store
                .save_event(id, &event, Some(turn))
                .await
                .expect("save");
        }
        let mut conversation =
            Conversation::from_events(store.load_events(id).await.expect("load"));
        let rewind = conversation.rewind(1).expect("a turn to rewind");
        store.save_rewind(id, &rewind).await.expect("rewind");
    }
    let found = store
        .search_sessions(
            "zephyrine",
            10,
            SessionReach::Store(SessionFilter::default()),
        )
        .await
        .expect("search");
    let ids: Vec<Uuid> = found.iter().map(|found| found.session.id).collect();
    assert_eq!(ids, [kept], "only a match the history shows counts");
    let seed = store
        .history_page(kept, HistoryEdge::After(0), 1)
        .await
        .expect("the history")
        .entries
        .first()
        .map(|entry| entry.position);
    assert_eq!(found.first().and_then(|found| found.excerpt_position), seed);
}

/// A session ranks by the best match its history shows: one whose best match a rewind took
/// ranks by its next best, behind a session whose match it would have beaten.
#[tokio::test]
async fn a_session_ranks_by_the_best_match_its_history_shows() {
    use meka_base::conversation::{Conversation, Event, Message};
    let store = Store::for_test().await;
    let save = |id: Uuid, turn: Uuid, words: &'static str| {
        let store = store.clone();
        async move {
            for event in [
                Event::Append(Message::user(words)),
                Event::Append(Message::assistant_text("Noted.")),
            ] {
                store
                    .save_event(id, &event, Some(turn))
                    .await
                    .expect("save");
            }
        }
    };
    let rewound = plain_session(&store, "seed").await;
    save(
        rewound,
        Uuid::new_v4(),
        "zephyrine zephyrine zephyrine zephyrine zephyrine zephyrine",
    )
    .await;
    let mut conversation =
        Conversation::from_events(store.load_events(rewound).await.expect("load"));
    let rewind = conversation.rewind(1).expect("a turn to rewind");
    store.save_rewind(rewound, &rewind).await.expect("rewind");
    save(
        rewound,
        Uuid::new_v4(),
        "one zephyrine among a good many other words in a long and rambling sentence",
    )
    .await;
    let shown = plain_session(&store, "seed").await;
    save(shown, Uuid::new_v4(), "zephyrine").await;

    let found = store
        .search_sessions(
            "zephyrine",
            10,
            SessionReach::Store(SessionFilter::default()),
        )
        .await
        .expect("search");
    let ids: Vec<Uuid> = found.iter().map(|found| found.session.id).collect();
    assert_eq!(ids, [shown, rewound]);
}

/// A session's stretches follow every row that can move them, the cache they are kept in
/// included: a prompt a turn took back is no stretch until the row after it joins a message to
/// it.
#[tokio::test]
async fn the_stretches_follow_a_prompt_joined_after_they_were_read() {
    use meka_base::conversation::{ContentBlock, Event, Message};
    let store = Store::for_test().await;
    let id = plain_session(&store, "seed").await;
    let turn = Uuid::new_v4();
    // A prompt opens with its context block, which is how it is stored: as the blocks it is.
    let prompt = Message::user_turn("now", "the prompt", Vec::new());
    let mut joined = prompt.clone();
    joined.content.push(ContentBlock::Text {
        text: "and a message joined to it".to_string(),
        provider_fields: None,
    });
    for event in [Event::Append(prompt), Event::Repair {
        replaced_count: 1,
        messages: Vec::new(),
    }] {
        store
            .save_event(id, &event, Some(turn))
            .await
            .expect("save");
    }
    assert!(
        store.rewound(id).await.expect("stretches").is_empty(),
        "a prompt taken back alone is withdrawn, and stays where it was said"
    );
    store
        .save_event(id, &Event::Append(joined), Some(turn))
        .await
        .expect("save");
    let stretches = store.rewound(id).await.expect("stretches");
    assert!(
        matches!(stretches.as_slice(), [stretch] if stretch.joined),
        "{stretches:?}"
    );
}

/// A page says more lies past it only when an item does: rows past a full page that the history
/// leaves out, here a redaction, are no reason for another page.
#[tokio::test]
async fn a_full_page_with_only_unsaid_rows_past_it_says_nothing_more() {
    use meka_base::conversation::Event;
    let store = Store::for_test().await;
    let id = plain_session(&store, "seed").await;
    store
        .save_event(
            id,
            &Event::Append(meka_base::conversation::Message::assistant_text("One.")),
            None,
        )
        .await
        .expect("save");
    store
        .save_event(id, &Event::Redact { images: Vec::new() }, None)
        .await
        .expect("save");
    let up = store
        .history_page(id, HistoryEdge::After(0), 2)
        .await
        .expect("page");
    assert_eq!((up.entries.len(), up.more), (2, false), "{up:?}");
    let down = store
        .history_page(id, HistoryEdge::Before(None), 2)
        .await
        .expect("page");
    assert_eq!((down.entries.len(), down.more), (2, false), "{down:?}");
    let one = store
        .history_page(id, HistoryEdge::Before(None), 1)
        .await
        .expect("page");
    assert_eq!((one.entries.len(), one.more), (1, true), "{one:?}");
}

/// A turn two compactions kept in a row is a copy of a copy: the context stands it for the row
/// it was said in, and a rewind that takes it takes that row out of the history too, where it
/// was said before the compactions, beside what came after them, as two ranges of history.
#[tokio::test]
async fn a_turn_kept_twice_is_said_and_rewound_where_it_was_said() {
    use meka_base::conversation::{Conversation, Event, Message};
    let store = Store::for_test().await;
    let id = plain_session(&store, "seed").await;
    let turns: Vec<Uuid> = (0..3).map(|_| Uuid::new_v4()).collect();
    for (turn, words) in turns.iter().zip(["one?", "two?"]) {
        store
            .save_event(id, &Event::Append(Message::user(words)), Some(*turn))
            .await
            .expect("ask");
        store
            .save_event(
                id,
                &Event::Append(Message::assistant_text("Yes.")),
                Some(*turn),
            )
            .await
            .expect("answer");
    }
    let kept = vec![Message::user("two?"), Message::assistant_text("Yes.")];
    for _ in 0..2 {
        let conversation = Conversation::from_events(store.load_events(id).await.expect("load"));
        let boundary = Event::CompactBoundary {
            summary: Message::user("the summary"),
            replaced_count: conversation.len(),
            record: meka_base::conversation::CompactionRecord::for_test(),
            loaded_tools_snapshot: Default::default(),
            checklist_snapshot: Default::default(),
        };
        store
            .save_compaction(id, &boundary, &kept, None)
            .await
            .expect("compact");
    }
    for event in [
        Event::Append(Message::user("three?")),
        Event::Append(Message::assistant_text("Yes.")),
    ] {
        store
            .save_event(id, &event, Some(turns[2]))
            .await
            .expect("save");
    }
    let said = |entries: &[HistoryEntry]| -> Vec<String> {
        entries
            .iter()
            .map(|entry| match &entry.kind {
                HistoryKind::Message { message, .. } => message.text_content(),
                HistoryKind::Compaction { generation, .. } => {
                    format!("compaction {generation}")
                }
                HistoryKind::Rewind { turns, .. } => format!("rewind {turns}"),
                HistoryKind::Join { .. } => "join".to_string(),
                HistoryKind::CompactionFailed { .. } => "compaction failed".to_string(),
            })
            .collect()
    };
    let before = store
        .history_page(id, HistoryEdge::Before(None), 100)
        .await
        .expect("read");
    assert_eq!(said(&before.entries), [
        "seed",
        "one?",
        "Yes.",
        "two?",
        "Yes.",
        "compaction 1",
        "compaction 2",
        "three?",
        "Yes.",
    ]);
    let said_at: Vec<i64> = before.entries.iter().map(|entry| entry.position).collect();

    let view = store.load_view_events_with_stamps(id).await.expect("view");
    let links: Vec<i64> = view.iter().filter_map(|(stamp, _)| stamp.copy_of).collect();
    assert_eq!(links.len(), 2, "the second compaction's copies: {view:?}");
    let originals = store
        .original_positions(id, links.clone())
        .await
        .expect("positions");
    let stood_for: Vec<(i64, Option<Uuid>)> = view
        .iter()
        .filter(|(stamp, _)| stamp.copy_of.is_some())
        .map(|(stamp, _)| {
            let link = stamp.copy_of.expect("a copy");
            let said = stamp.said.as_ref().expect("a copy says where it was said");
            (
                *originals.get(&link).expect("each link resolves"),
                said.turn_id,
            )
        })
        .collect();
    assert_eq!(stood_for, [
        (said_at[3], Some(turns[1])),
        (said_at[4], Some(turns[1]))
    ]);

    let mut conversation = Conversation::from_events(store.load_events(id).await.expect("load"));
    let rewind = conversation.rewind(2).expect("two turns to rewind");
    store.save_rewind(id, &rewind).await.expect("rewind");
    let after = store
        .history_page(id, HistoryEdge::Before(None), 100)
        .await
        .expect("read");
    assert_eq!(said(&after.entries), [
        "seed",
        "one?",
        "Yes.",
        "compaction 1",
        "compaction 2",
        "rewind 2",
    ]);
    let Some(HistoryKind::Rewind { rows, .. }) = after.entries.last().map(|entry| &entry.kind)
    else {
        panic!("the rewind is said last: {after:?}");
    };
    assert_eq!(rows, &vec![
        said_at[3]..=said_at[4],
        said_at[7]..=said_at[8]
    ]);
}

/// The history says each row once, where it was said: a compaction's kept copies are left out
/// for the rows they copy, each compaction is numbered across pages, what a rewind took is left
/// out with the rewind saying what it took, and a page reads past what it leaves out rather
/// than coming back short while more remains.
#[tokio::test]
async fn the_history_says_each_row_once_and_what_a_rewind_took() {
    use meka_base::conversation::{Conversation, Event, Message};
    let store = Store::for_test().await;
    let id = plain_session(&store, "seed").await;
    let mut conversation =
        Conversation::from_events(store.load_events(id).await.expect("the seed"));
    let save = async |conversation: &mut Conversation, event: Event| {
        store.save_event(id, &event, None).await.expect("save");
        *conversation = Conversation::from_events(
            conversation
                .events()
                .iter()
                .cloned()
                .chain([event])
                .collect(),
        );
    };
    save(&mut conversation, Event::Append(Message::user("one?"))).await;
    save(
        &mut conversation,
        Event::Append(Message::assistant_text("One.")),
    )
    .await;
    let compact = async |conversation: &mut Conversation, kept: Vec<Message>| {
        let boundary = Event::CompactBoundary {
            summary: Message::user("the summary"),
            replaced_count: conversation.len(),
            record: meka_base::conversation::CompactionRecord::for_test(),
            loaded_tools_snapshot: Default::default(),
            checklist_snapshot: Default::default(),
        };
        store
            .save_compaction(id, &boundary, &kept, None)
            .await
            .expect("compact");
        *conversation = Conversation::from_events(store.load_events(id).await.expect("load"));
    };
    // The first compaction keeps the turn it summarizes, as copies after its boundary.
    compact(&mut conversation, vec![
        Message::user("one?"),
        Message::assistant_text("One."),
    ])
    .await;
    for words in ["two?", "three?", "four?"] {
        save(&mut conversation, Event::Append(Message::user(words))).await;
        save(
            &mut conversation,
            Event::Append(Message::assistant_text("Yes.")),
        )
        .await;
    }
    let rewind = conversation.rewind(2).expect("two turns to rewind");
    store.save_rewind(id, &rewind).await.expect("rewind");
    compact(&mut conversation, Vec::new()).await;

    let whole = store
        .history_page(id, HistoryEdge::Before(None), 100)
        .await
        .expect("read");
    assert!(!whole.more);
    let said: Vec<String> = whole
        .entries
        .iter()
        .map(|entry| match &entry.kind {
            HistoryKind::Message { message, .. } => message.text_content(),
            HistoryKind::Compaction { generation, .. } => format!("compaction {generation}"),
            HistoryKind::Rewind { turns, .. } => format!("rewind {turns}"),
            HistoryKind::Join { .. } => "join".to_string(),
            HistoryKind::CompactionFailed { .. } => "compaction failed".to_string(),
        })
        .collect();
    assert_eq!(said, [
        "seed",
        "one?",
        "One.",
        "compaction 1",
        "two?",
        "Yes.",
        "rewind 2",
        "compaction 2",
    ]);
    let Some(HistoryKind::Rewind { rows, .. }) = whole.entries.get(6).map(|entry| &entry.kind)
    else {
        panic!(
            "the rewind is said where it was written: {:?}",
            whole.entries
        );
    };
    assert!(
        whole
            .entries
            .iter()
            .all(|entry| !rows.iter().any(|rows| rows.contains(&entry.position))),
        "what it took is out of the history"
    );

    // Two at a time from the end: the page past the rewind's stretch is full, and the walk back
    // meets the whole without a gap or an overlap.
    let mut walked: Vec<i64> = Vec::new();
    let mut edge = HistoryEdge::Before(None);
    loop {
        let page = store.history_page(id, edge, 2).await.expect("page");
        assert!(page.entries.len() == 2 || !page.more, "{page:?}");
        let mut positions: Vec<i64> = page.entries.iter().map(|entry| entry.position).collect();
        let first = positions.first().copied();
        positions.append(&mut walked);
        walked = positions;
        match (page.more, first) {
            (true, Some(first)) => edge = HistoryEdge::Before(Some(first)),
            _ => break,
        }
    }
    let whole_positions: Vec<i64> = whole.entries.iter().map(|entry| entry.position).collect();
    assert_eq!(walked, whole_positions);
    // A page read either way numbers its compaction as the whole history does.
    let last = store
        .history_page(id, HistoryEdge::Before(None), 1)
        .await
        .expect("page");
    assert!(
        matches!(last.entries[0].kind, HistoryKind::Compaction {
            generation: 2,
            ..
        }),
        "{last:?}"
    );
    let older = store
        .history_page(id, HistoryEdge::After(whole_positions[3] - 1), 1)
        .await
        .expect("page");
    assert!(
        matches!(older.entries[0].kind, HistoryKind::Compaction {
            generation: 1,
            ..
        }),
        "{older:?}"
    );
    let newer = store
        .history_page(id, HistoryEdge::After(whole_positions[6]), 5)
        .await
        .expect("page");
    assert!(
        matches!(newer.entries[..], [HistoryEntry {
            kind: HistoryKind::Compaction { generation: 2, .. },
            ..
        }]),
        "{newer:?}"
    );
    assert!(!newer.more);
}

/// A prompt a turn took back to join a message to it is out of the history, and the row that
/// took it says which positions it took, ahead of the message it joined; one withdrawn because
/// the provider rejected it stays, as the screen leaves it.
#[allow(
    clippy::single_range_in_vec_init,
    reason = "a stretch's rows are a list of runs, and these hold one run"
)]
#[tokio::test]
async fn a_joined_prompt_is_said_once_and_a_withdrawn_one_stays() {
    use meka_base::conversation::{ContentBlock, Event, Message};
    let store = Store::for_test().await;
    let id = plain_session(&store, "seed").await;
    let prompt = Message::user_turn("then", "old?", Vec::new());
    let mut joined = prompt.clone();
    joined.content.push(ContentBlock::Text {
        text: "and this".to_string(),
        provider_fields: None,
    });
    for event in [
        Event::Append(prompt),
        Event::Repair {
            replaced_count: 1,
            messages: Vec::new(),
        },
        Event::Append(joined),
    ] {
        store.save_event(id, &event, None).await.expect("save");
    }
    let page = store
        .history_page(id, HistoryEdge::Before(None), 10)
        .await
        .expect("read");
    let positions: Vec<i64> = page.entries.iter().map(|entry| entry.position).collect();
    assert!(
        matches!(&page.entries[..], [
            HistoryEntry {
                kind: HistoryKind::Message { .. },
                ..
            },
            HistoryEntry {
                kind: HistoryKind::Join { .. },
                ..
            },
            HistoryEntry {
                kind: HistoryKind::Message { .. },
                ..
            },
        ]),
        "{page:?}"
    );
    let HistoryKind::Join { rows } = &page.entries[1].kind else {
        unreachable!("matched above");
    };
    assert_eq!(rows, &vec![positions[0] + 1..=positions[1] - 1]);

    let refused = plain_session(&store, "seed").await;
    let turn = Uuid::new_v4();
    store
        .turn_store()
        .open_turn(
            refused,
            turn,
            meka_base::turn::TurnSource::Client,
            meka_base::permission::Permission::Read,
            "2026-10-29T00:00:00+00:00",
        )
        .await
        .expect("open");
    for event in [Event::Append(Message::user("refused?")), Event::Repair {
        replaced_count: 1,
        messages: Vec::new(),
    }] {
        store
            .save_event(refused, &event, Some(turn))
            .await
            .expect("save");
    }
    let page = store
        .history_page(refused, HistoryEdge::Before(None), 10)
        .await
        .expect("read");
    let said: Vec<String> = page
        .entries
        .iter()
        .filter_map(|entry| match &entry.kind {
            HistoryKind::Message { message, .. } => Some(message.text_content()),
            _ => None,
        })
        .collect();
    assert_eq!(said, ["seed", "refused?"], "{page:?}");
}

/// What a session's conversation no longer holds is read back by row. A rewind, written
/// between turns, takes the turns it took and says how many; a turn taking its prompt back to
/// join a message to it takes the prompt and its own row; a prompt withdrawn because the
/// provider rejected it takes nothing, since the live run left it on the screen. A session with
/// no empty repair has nothing taken.
#[allow(
    clippy::single_range_in_vec_init,
    reason = "a stretch's rows are a list of runs, and these hold one run"
)]
#[tokio::test]
async fn a_rewound_stretch_is_read_back_by_row() {
    use meka_base::conversation::{ContentBlock, Conversation, Event, Message};
    let store = Store::for_test().await;
    let id = plain_session(&store, "words").await;
    assert_eq!(store.rewound(id).await.expect("read"), Vec::new());

    let (one, two) = (Uuid::new_v4(), Uuid::new_v4());
    for turn in [one, two] {
        store
            .turn_store()
            .open_turn(
                id,
                turn,
                meka_base::turn::TurnSource::Client,
                meka_base::permission::Permission::Read,
                "2026-10-29T00:00:00+00:00",
            )
            .await
            .expect("open");
    }
    let mut conversation = Conversation::new();
    // A prompt opens with its context block, which is how it is stored: as the blocks it is.
    let prompt = Message::user_turn("now", "two?", Vec::new());
    let mut both = prompt.clone();
    both.content.push(ContentBlock::Text {
        text: "and this".to_string(),
        provider_fields: None,
    });
    for (turn, event) in [
        (
            one,
            Event::Append(Message::user_turn("now", "one?", Vec::new())),
        ),
        (one, Event::Append(Message::assistant_text("One."))),
        (two, Event::Append(prompt)),
        (two, Event::Repair {
            replaced_count: 1,
            messages: Vec::new(),
        }),
        (two, Event::Append(both)),
        (two, Event::Append(Message::assistant_text("Two."))),
    ] {
        store
            .save_event(id, &event, Some(turn))
            .await
            .expect("save");
        conversation = Conversation::from_events(
            conversation
                .events()
                .iter()
                .cloned()
                .chain([event])
                .collect(),
        );
    }
    let rewind = conversation.rewind(1).expect("a turn to rewind");
    store
        .save_rewind(id, &rewind)
        .await
        .expect("save the rewind");
    let rows: Vec<i64> = store
        .log_page_before(id, None, 20)
        .await
        .expect("read the log")
        .iter()
        .map(|row| row.id)
        .collect();
    // The seed row, turn one's two, turn two's four, the rewind.
    assert_eq!(store.rewound(id).await.expect("read"), vec![
        Rewound {
            rows: vec![rows[3]..=rows[3]],
            at: rows[4],
            joined: true,
            turns: 0,
        },
        Rewound {
            rows: vec![rows[3]..=rows[6]],
            at: rows[7],
            joined: false,
            turns: 1,
        },
    ]);

    // A second rewind takes turn one and the first rewind's row with it: the turns its rows
    // were written in, two, though it dropped one turn of the view.
    let rewind = conversation.rewind(1).expect("a turn to rewind");
    store
        .save_rewind(id, &rewind)
        .await
        .expect("save the rewind");
    let last = store
        .last_log_row(id)
        .await
        .expect("read the end")
        .expect("rows");
    assert!(
        store.rewound(id).await.expect("read").contains(&Rewound {
            rows: vec![rows[1]..=rows[7]],
            at: last,
            joined: false,
            turns: 2,
        }),
        "{:?}",
        store.rewound(id).await
    );

    // A repair row that is not JSON, as a hand edit or a torn write leaves one, is skipped
    // with the rest of what cannot be read rather than failing the question.
    let torn = plain_session(&store, "words").await;
    let session = torn.to_string();
    store
        .connection
        .call(move |connection| -> rusqlite::Result<_> {
            connection.execute(
                "INSERT INTO messages (session_id, kind, content, created_at) \
                     VALUES (?1, ?2, '{not json', ?3)",
                rusqlite::params![session, REPAIR_KIND, chrono::Utc::now().to_rfc3339()],
            )
        })
        .await
        .expect("insert the corrupt row");
    assert_eq!(store.rewound(torn).await.expect("read"), Vec::new());

    // A join in a log written before turns were recorded names no turn, and is a join all the
    // same: the message it joined brings the prompt back.
    let unturned = plain_session(&store, "words").await;
    let prompt = Message::user_turn("then", "old?", Vec::new());
    let mut joined = prompt.clone();
    joined.content.push(ContentBlock::Text {
        text: "and this".to_string(),
        provider_fields: None,
    });
    for event in [
        Event::Append(prompt),
        Event::Repair {
            replaced_count: 1,
            messages: Vec::new(),
        },
        Event::Append(joined),
    ] {
        store
            .save_event(unturned, &event, None)
            .await
            .expect("save");
    }
    let taken = store.rewound(unturned).await.expect("read");
    assert!(
        taken.len() == 1 && taken.iter().all(|stretch| stretch.joined),
        "{taken:?}"
    );

    let refused = plain_session(&store, "words").await;
    let turn = Uuid::new_v4();
    store
        .turn_store()
        .open_turn(
            refused,
            turn,
            meka_base::turn::TurnSource::Client,
            meka_base::permission::Permission::Read,
            "2026-10-29T00:00:00+00:00",
        )
        .await
        .expect("open");
    for event in [Event::Append(Message::user("refused?")), Event::Repair {
        replaced_count: 1,
        messages: Vec::new(),
    }] {
        store
            .save_event(refused, &event, Some(turn))
            .await
            .expect("save");
    }
    assert_eq!(store.rewound(refused).await.expect("read"), Vec::new());
}

/// What the session's own profile served last is its latest reply's profile, past a reply a
/// rewind took out of the history and one a fallback served.
#[tokio::test]
async fn the_last_context_reply_profile_skips_a_rewound_reply_and_a_fallback_s() {
    use meka_base::conversation::{Conversation, Event, Message, ReplyRecord};
    let store = Store::for_test().await;
    let id = plain_session(&store, "words").await;
    let turns = [Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4()];
    for turn in turns {
        store
            .turn_store()
            .open_turn(
                id,
                turn,
                meka_base::turn::TurnSource::Client,
                meka_base::permission::Permission::Read,
                "2026-11-11T00:00:00+00:00",
            )
            .await
            .expect("open");
    }
    let mut conversation = Conversation::new();
    for (turn, profile) in turns.into_iter().zip(["work", "side", "backup"]) {
        let (prompt, answer) = (Message::user("again?"), Message::assistant_text("Again."));
        store
            .save_events_atomic_marking_inbox(
                id,
                vec![
                    RecordedEvent::from(Event::Append(prompt.clone())),
                    RecordedEvent::reply(answer.clone(), ReplyRecord {
                        stop: None,
                        cut: None,
                        model: None,
                        profile: Some(profile.to_string()),
                        usage: None,
                        provider_fields: None,
                    }),
                ],
                &[],
                Some(turn),
            )
            .await
            .expect("save");
        conversation = Conversation::from_events(
            conversation
                .events()
                .iter()
                .cloned()
                .chain([Event::Append(prompt), Event::Append(answer)])
                .collect(),
        );
        if profile == "side" {
            let rewind = conversation.rewind(1).expect("a turn to rewind");
            store
                .save_rewind(id, &rewind)
                .await
                .expect("save the rewind");
        }
    }
    store
        .turn_store()
        .close_turn(
            turns[2],
            &meka_base::turn::TurnEnding::succeeded(
                meka_base::conversation::StopReason::EndTurn,
                Default::default(),
            )
            .served_by(Some("backup".to_string())),
        )
        .await
        .expect("close");
    assert_eq!(
        store
            .last_context_reply_profile(id)
            .await
            .expect("read")
            .as_deref(),
        Some("work")
    );
}

/// The context a compaction leaves holds the copies of the turn it kept and nothing before its
/// boundary, so a kept reply still names its profile and a compaction that kept no turn
/// leaves none.
#[tokio::test]
async fn the_last_context_reply_profile_reads_only_what_the_latest_compaction_left() {
    use meka_base::conversation::{Conversation, Event, Message, ReplyRecord};
    let store = Store::for_test().await;
    let id = plain_session(&store, "words").await;
    let (prompt, answer) = (Message::user("again?"), Message::assistant_text("Again."));
    store
        .save_events_atomic_marking_inbox(
            id,
            vec![
                RecordedEvent::from(Event::Append(prompt.clone())),
                RecordedEvent::reply(answer.clone(), ReplyRecord {
                    stop: None,
                    cut: None,
                    model: None,
                    profile: Some("work".to_string()),
                    usage: None,
                    provider_fields: None,
                }),
            ],
            &[],
            None,
        )
        .await
        .expect("save");
    for (kept, profile) in [(vec![prompt, answer], Some("work")), (Vec::new(), None)] {
        let conversation = Conversation::from_events(store.load_events(id).await.expect("load"));
        let boundary = Event::CompactBoundary {
            summary: Message::user("the summary"),
            replaced_count: conversation.len(),
            record: meka_base::conversation::CompactionRecord::for_test(),
            loaded_tools_snapshot: Default::default(),
            checklist_snapshot: Default::default(),
        };
        store
            .save_compaction(id, &boundary, &kept, None)
            .await
            .expect("compact");
        assert_eq!(
            store
                .last_context_reply_profile(id)
                .await
                .expect("read")
                .as_deref(),
            profile,
            "{} kept",
            kept.len()
        );
    }
}

/// A rewind and a withdrawal take the one door into `messages`, so an image inside the repair
/// they write rests in a blob like an image a turn saved, and the row carries its reference.
#[tokio::test]
async fn a_rewind_externalizes_images_like_a_save() {
    let store = Store::for_test().await;
    let id = plain_session(&store, "words").await;
    let with_image = meka_base::conversation::Message::user_with_images("look", vec![
        meka_base::image::ImageSource::Base64 {
            media_type: "image/png".to_string(),
            data: "QUJD".to_string(),
        },
    ]);
    store
        .save_rewind(id, &meka_base::conversation::Event::Repair {
            replaced_count: 0,
            messages: vec![with_image.clone()],
        })
        .await
        .expect("save the rewind");
    store
        .save_event_resetting_inbox(
            id,
            &meka_base::conversation::Event::Repair {
                replaced_count: 0,
                messages: vec![with_image],
            },
            &[],
            chrono::Utc::now(),
            None,
        )
        .await
        .expect("save the withdrawal");
    assert_eq!(
        store.blob_count().await.expect("count"),
        1,
        "one image, stored once, referenced by both rows"
    );
    let events = store.load_events(id).await.expect("load");
    let inline = events.iter().any(|event| {
        let meka_base::conversation::Event::Repair { messages, .. } = event else {
            return false;
        };
        messages.iter().any(|message| {
            message.content.iter().any(|block| {
                matches!(block, meka_base::conversation::ContentBlock::Image {
                    source: meka_base::image::ImageSource::Base64 { .. }
                })
            })
        })
    });
    assert!(!inline, "no row carries the bytes inline: {events:?}");
}

/// `-n 0` is every session, with no page after it, as it is on every listing that takes a
/// count.
#[tokio::test]
async fn a_zero_limit_lists_every_session_with_no_next_page() {
    let store = Store::for_test().await;
    for words in ["one", "two", "three"] {
        plain_session(&store, words).await;
    }
    let (rows, next) = store
        .list_sessions(0, None, &SessionFilter::default())
        .await
        .expect("list");
    assert_eq!(rows.len(), 3);
    assert_eq!(next, None);
    let (rows, next) = store
        .list_sessions(2, None, &SessionFilter::default())
        .await
        .expect("list");
    assert_eq!(rows.len(), 2);
    assert!(next.is_some(), "a bounded page still says there is more");
}

/// The SQL title rule skips a `user_blocks` row it cannot read as the decoder skips it, so
/// a corrupt row hides neither the listing nor the resume that reads the row through it: one
/// that is not JSON, and one that is JSON but not an array of blocks, whose bare string
/// element `json_extract` would refuse as malformed for the whole listing.
#[tokio::test]
async fn a_corrupt_user_blocks_row_hides_nothing() {
    let store = Store::for_test().await;
    let id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create");
    let session = id.to_string();
    // Ahead of the words, so the title rule meets them before it finds the words.
    store
        .connection
        .call(move |connection| -> rusqlite::Result<_> {
            for content in ["{not json", "[\"hello\"]"] {
                connection.execute(
                    "INSERT INTO messages (session_id, kind, content, created_at) \
                         VALUES (?1, 'user_blocks', ?2, ?3)",
                    rusqlite::params![session, content, chrono::Utc::now().to_rfc3339()],
                )?;
            }
            Ok(())
        })
        .await
        .expect("insert the corrupt rows");
    store
        .save_event(
            id,
            &meka_base::conversation::Event::Append(meka_base::conversation::Message::user(
                "the words",
            )),
            None,
        )
        .await
        .expect("seed");
    let (rows, _) = store
        .list_sessions(10, None, &SessionFilter::default())
        .await
        .expect("the listing survives the row");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].title, "the words");
    assert_eq!(row(&store, id).await.title, "the words");
}

/// A session expires as a tree: an old sub-agent under a kept root stays, since every other
/// door treats the two as one unit, and a root that expires takes its sub-agents however they
/// are dated.
#[tokio::test]
async fn the_retention_sweep_takes_a_root_and_its_sub_agents_together() {
    let store = Store::for_test().await;
    let kept_root = plain_session(&store, "pinned root").await;
    let old_child = plain_session(&store, "an old sub-agent under it").await;
    store.mark_spawned_for_test(old_child, kept_root).await;
    let expired_root = plain_session(&store, "expired root").await;
    let fresh_child = plain_session(&store, "a sub-agent dated after the cutoff").await;
    store.mark_spawned_for_test(fresh_child, expired_root).await;
    let old = (chrono::Utc::now() - chrono::TimeDelta::days(100)).to_rfc3339();
    for id in [kept_root, old_child, expired_root] {
        store
            .set_session_updated_at_for_test(id, &old)
            .await
            .expect("backdate");
    }
    store
        .update_session(kept_root, SessionPatch {
            pinned: Some(true),
            ..Default::default()
        })
        .await
        .expect("pin");

    let sweep = store
        .delete_expired_sessions(std::time::Duration::from_secs(30 * 86_400))
        .await
        .expect("sweep");
    assert_eq!(
        sweep.deleted, 1,
        "one root; its sub-agent went by the cascade"
    );
    assert!(store.session_exists(kept_root).await.expect("exists"));
    assert!(
        store.session_exists(old_child).await.expect("exists"),
        "an old sub-agent under a kept root is kept with it"
    );
    assert!(!store.session_exists(expired_root).await.expect("exists"));
    assert!(
        !store.session_exists(fresh_child).await.expect("exists"),
        "a sub-agent goes with its root whatever its own date"
    );
}

/// The sweep locks a root as a tree: a sub-agent another process is running keeps its root,
/// since the cascade would take the child from under that process, and the sweep reports the
/// root as left open rather than deleted.
#[tokio::test]
async fn the_retention_sweep_spares_a_root_whose_sub_agent_another_process_holds() {
    let store = Store::for_test().await;
    let root = plain_session(&store, "an old root").await;
    let child = plain_session(&store, "a sub-agent somebody is running").await;
    store.mark_spawned_for_test(child, root).await;
    let old = (chrono::Utc::now() - chrono::TimeDelta::days(100)).to_rfc3339();
    for id in [root, child] {
        store
            .set_session_updated_at_for_test(id, &old)
            .await
            .expect("backdate");
    }
    let held = store.lock_session(child).expect("hold the sub-agent");

    let sweep = store
        .delete_expired_sessions(std::time::Duration::from_secs(30 * 86_400))
        .await
        .expect("sweep");
    assert_eq!(
        sweep.deleted, 0,
        "the root is not taken from under its child"
    );
    assert_eq!(
        sweep.attached_elsewhere, 1,
        "and it is reported as left open"
    );
    assert!(store.session_exists(root).await.expect("exists"));
    assert!(store.session_exists(child).await.expect("exists"));
    drop(held);
}

/// The copy names the same conversation, so it keeps the title; it is a new session, so it
/// starts unpinned. An import restores both as the archive carried them.
#[tokio::test]
async fn a_fork_keeps_the_title_and_starts_unpinned_and_an_import_restores_both() {
    let store = Store::for_test().await;
    let source = plain_session(&store, "words").await;
    store
        .update_session(source, SessionPatch {
            title: Some(Some("Kept".to_string())),
            pinned: Some(true),
            ..Default::default()
        })
        .await
        .expect("label and pin");

    let copy = store
        .fork_session_for_test(source, ForkOverrides::default())
        .await
        .expect("fork")
        .expect("the source exists");
    let copied = row(&store, copy).await;
    assert_eq!(copied.title, "Kept");
    assert_eq!(copied.pinned_at, None);

    let imported = Uuid::new_v4();
    store
        .import_sessions(
            vec![ImportSessionRecord {
                new_id: imported,
                new_parent_id: None,
                created_at: "2026-01-01T00:00:00Z".to_string(),
                cwd: None,
                permission: meka_base::permission::Permission::Read,
                approvals: false,
                capabilities_json: None,
                additional_roots: Vec::new(),
                subagent_spec_json: None,
                profile: "test-profile".to_string(),
                project: String::new(),
                title: Some("From the archive".to_string()),
                pinned_at: Some("2026-02-02T00:00:00+00:00".to_string()),
                stats: Default::default(),
                turns: Vec::new(),
                events: Vec::new(),
                scratchpad_entries: Vec::new(),
            }],
            Vec::new(),
        )
        .await
        .expect("import");
    let restored = row(&store, imported).await;
    assert_eq!(restored.title, "From the archive");
    assert_eq!(
        restored.pinned_at.as_deref(),
        Some("2026-02-02T00:00:00+00:00")
    );
}

/// The regression this whole arrangement exists for: a session created on one profile must
/// still name that profile afterwards, so resuming it does not silently move the conversation.
#[tokio::test]
async fn a_session_keeps_the_profile_it_was_created_on() {
    let store = Store::for_test().await;
    let id = store
        .create_session(None, "openaiprof".to_string())
        .await
        .expect("create");

    assert_eq!(
        store.recorded_profile(id).await.expect("read"),
        Some("openaiprof".to_string())
    );
}

/// Repinning is what every "change the provider" surface lands on, and it has to stick.
#[tokio::test]
async fn a_session_can_be_moved_to_another_profile() {
    let store = Store::for_test().await;
    let id = store
        .create_session(None, "openaiprof".to_string())
        .await
        .expect("create");

    store
        .update_session(id, SessionPatch {
            profile: Some("claudeprof".to_string()),
            ..Default::default()
        })
        .await
        .expect("repin");
    assert_eq!(
        store.recorded_profile(id).await.expect("read"),
        Some("claudeprof".to_string())
    );
}

/// A session that is gone reads as absent rather than as a profile named nothing, so a caller
/// can tell "no such session" from "this session runs on ''".
#[tokio::test]
async fn a_missing_session_has_no_recorded_profile() {
    let store = Store::for_test().await;
    assert_eq!(
        store.recorded_profile(Uuid::new_v4()).await.expect("read"),
        None
    );
    assert!(
        matches!(
            store
                .update_session(Uuid::new_v4(), SessionPatch {
                    profile: Some("anything".to_string()),
                    ..Default::default()
                })
                .await,
            Err(MekaError::SessionNotFound(_))
        ),
        "a repin that matched no row says so rather than reporting success"
    );
}

/// A child records the profile it was given, not the one on its parent's row.
///
/// The two are the same on every ordinary path. They come apart for exactly as long as a repin
/// that could not take the runtime lock, which is what ACP's `session/set_config_option` does
/// mid-turn: the row moves, the agent does not, and a sub-agent spawned in that window ran on
/// one account while its row claimed the other. Whoever calls this owes it the profile the
/// sub-agent is actually built on; `agent_spawn` reads both from the same cell.
///
/// Asserted with the two deliberately different, because passing the parent's own profile
/// cannot tell the new behavior from the old.
#[tokio::test]
async fn a_child_session_records_the_profile_it_was_given_not_its_parents_row() {
    let store = Store::for_test().await;
    let parent = store
        .create_session(None, "openaiprof".to_string())
        .await
        .expect("parent");
    let (child, _lock) = store
        .create_child_session_for_test(
            parent,
            None,
            Vec::new(),
            None,
            "read".to_string(),
            "repinned-midturn".to_string(),
        )
        .await
        .expect("child");

    assert_eq!(
        store.recorded_profile(child).await.expect("read"),
        Some("repinned-midturn".to_string()),
        "the caller's profile, which is the one the sub-agent runs on"
    );
    assert_eq!(
        store.recorded_profile(parent).await.expect("read"),
        Some("openaiprof".to_string()),
        "and the parent's own row is left alone"
    );
}

/// Populate a session with the full spread of state a fork has to carry.
async fn seeded_session(store: &Store) -> Uuid {
    use meka_base::conversation::{Event, Message};

    let id = store
        .create_session(
            Some(PathBuf::from("/work/main")),
            "test-profile".to_string(),
        )
        .await
        .expect("create session");
    // Enough alternating turns that a copy which reordered the conversation would show it
    // rather than coincidentally matching. This does not prove the `ORDER BY id` in
    // `fork_session_into` is load-bearing: SQLite's index scan yields rowid order anyway, so
    // the clause states the requirement rather than repairing a scramble.
    for turn in 0..20 {
        for event in [
            Event::Append(Message::user(format!("ask {turn}"))),
            Event::Append(Message::assistant_text(format!("reply {turn}"))),
        ] {
            store
                .save_event(id, &event, None)
                .await
                .expect("save event");
        }
    }
    store
        .save_scratchpad_entry(id, "tool_1_output", "scratch")
        .await
        .expect("tool output");
    store
        .update_session(id, SessionPatch {
            roots: Some(vec![PathBuf::from("/work/shared")]),
            ..Default::default()
        })
        .await
        .expect("roots");
    store
        .save_session_stats(id, &meka_base::stats::SessionStatsSnapshot {
            turns: 3,
            turn_position: Some(meka_base::stats::TurnPosition {
                prompt_index: 2,
                turn_index: 3,
            }),
            input_tokens: 4242,
            ..Default::default()
        })
        .await
        .expect("stats");
    id
}

/// A reply's own fields and its record's are kept with its row, read back with it, and carried
/// by a fork and by an archive, so nothing a provider returned is lost on the way.
#[tokio::test]
async fn a_reply_keeps_its_own_fields_and_its_record_wherever_its_row_goes() {
    use meka_base::conversation::{ContentBlock, Event, Message, Role};
    let store = Store::for_test().await;
    let source = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("session");
    let fields = |value: serde_json::Value| value.as_object().cloned();
    let reply = Message {
        role: Role::Assistant,
        content: vec![ContentBlock::Text {
            text: "hi".to_string(),
            provider_fields: None,
        }],
        provider_fields: fields(serde_json::json!({"reasoning_details": [{"index": 0}]})),
    };
    let record = meka_base::conversation::ReplyRecord {
        stop: Some(meka_base::conversation::Stop::of(
            meka_base::conversation::StopReason::EndTurn,
        )),
        cut: None,
        model: None,
        profile: None,
        usage: None,
        provider_fields: fields(serde_json::json!({"id": "gen-1"})),
    };
    store
        .save_events_atomic_marking_inbox(
            source,
            vec![
                RecordedEvent::from(Event::Append(Message::user("hello"))),
                RecordedEvent::reply(reply.clone(), record.clone()),
            ],
            &[],
            None,
        )
        .await
        .expect("save");
    let held = |events: Vec<(EventStamp, Event)>| {
        events
            .into_iter()
            .find_map(|(stamp, event)| match event {
                Event::Append(message) if message.role == Role::Assistant => {
                    Some((message, stamp.reply))
                }
                _ => None,
            })
            .expect("the reply")
    };
    let expected = (reply, Some(record));
    assert_eq!(
        held(
            store
                .load_events_with_timestamps(source)
                .await
                .expect("load")
        ),
        expected
    );
    let forked = store
        .fork_session_for_test(source, ForkOverrides::default())
        .await
        .expect("fork")
        .expect("source exists");
    assert_eq!(
        held(
            store
                .load_events_with_timestamps(forked)
                .await
                .expect("load")
        ),
        expected,
        "a fork carries them"
    );
    let archive = crate::export::build_session_export(&store, source)
        .await
        .expect("export");
    let plan = crate::export::plan_import(archive, crate::export::ImportInstallation {
        selected: None,
        default: None,
        configured: None,
        projects: Vec::new(),
        ..crate::export::ImportInstallation::for_test()
    })
    .expect("plans");
    let imported = plan.root_new_id;
    store
        .import_sessions(plan.records, plan.blobs)
        .await
        .expect("import");
    assert_eq!(
        held(
            store
                .load_events_with_timestamps(imported)
                .await
                .expect("load")
        ),
        expected,
        "an archive carries them"
    );
}

#[tokio::test]
async fn fork_copies_the_conversation_and_leaves_the_source_alone() {
    let store = Store::for_test().await;
    let source = seeded_session(&store).await;

    let forked = store
        .fork_session_for_test(source, ForkOverrides::default())
        .await
        .expect("fork")
        .expect("source exists");
    assert_ne!(forked, source);

    let copy_events = store.load_events(forked).await.expect("copy events");
    let source_events = store.load_events(source).await.expect("source events");
    assert_eq!(
        serde_json::to_string(&copy_events).expect("serialize copy"),
        serde_json::to_string(&source_events).expect("serialize source"),
        "the copy starts from the source's exact conversation"
    );
    assert_eq!(
        store
            .load_all_scratchpad_entries(forked)
            .await
            .expect("copy outputs"),
        store
            .load_all_scratchpad_entries(source)
            .await
            .expect("source outputs"),
        "scratchpad entries are referenced by name from tool inputs, so they must travel"
    );

    let copy = store
        .session_info(forked)
        .await
        .expect("info")
        .expect("row");
    let original = store
        .session_info(source)
        .await
        .expect("info")
        .expect("row");
    assert_eq!(copy.cwd, original.cwd);
    assert_eq!(copy.additional_roots, original.additional_roots);
    assert_eq!(copy.title, original.title);
    let copy_stats = store.load_session_stats(forked).await.expect("copy stats");
    assert_eq!(copy_stats.turns, 3);
    assert_eq!(copy_stats.input_tokens, 4242);
    assert_eq!(
        copy_stats.turn_position,
        Some(meka_base::stats::TurnPosition {
            prompt_index: 2,
            turn_index: 3,
        }),
        "the copy continues numbering where the source stood"
    );
    assert!(
        token_of(&store, forked).await.is_none(),
        "the bearer-token fingerprint is never inherited"
    );

    // The source is untouched: same event count, and still a listable root session.
    assert_eq!(
        store.load_events(source).await.expect("source").len(),
        40,
        "forking must not mutate the source"
    );
}

/// Regression: retention GC deletes by `updated_at` and runs at every agent startup, so a fork
/// that inherited a stale timestamp was swept before its first turn.
#[tokio::test]
async fn fork_stamps_fresh_timestamps_so_retention_gc_spares_it() {
    let store = Store::for_test().await;
    let source = seeded_session(&store).await;

    let stale = (chrono::Utc::now() - chrono::TimeDelta::days(100)).to_rfc3339();
    let source_string = source.to_string();
    store
        .connection
        .call(move |connection| {
            connection.execute(
                "UPDATE sessions SET created_at = ?1, updated_at = ?1 WHERE id = ?2",
                rusqlite::params![stale, source_string],
            )
        })
        .await
        .expect("age the source");

    let forked = store
        .fork_session_for_test(source, ForkOverrides::default())
        .await
        .expect("fork")
        .expect("source exists");

    let deleted = store
        .delete_expired_sessions(std::time::Duration::from_secs(90 * 86_400))
        .await
        .expect("retention sweep");
    assert_eq!(deleted.deleted, 1, "only the stale source is swept");
    assert!(
        store.session_exists(forked).await.expect("exists"),
        "the fork must survive the sweep that removes its stale source"
    );
}

/// A child links to its parent only through `parent_session_id`, and the sub-agent's *result*
/// already sits in the parent's own event log, so the copy is self-contained without it.
#[tokio::test]
async fn fork_does_not_copy_sub_agent_children() {
    let store = Store::for_test().await;
    let source = seeded_session(&store).await;
    // Bound rather than discarded only because the tuple's second element is a `Result` that
    // must be used. Nothing here needs the child's lock: `fork_session_into` and
    // `load_session_tree` take none.
    let _child = store
        .create_child_session_for_test(
            source,
            None,
            Vec::new(),
            None,
            "read".to_string(),
            "test-profile".to_string(),
        )
        .await
        .expect("child");

    let forked = store
        .fork_session_for_test(source, ForkOverrides::default())
        .await
        .expect("fork")
        .expect("source exists");

    let tree = store.load_session_tree(forked).await.expect("tree");
    assert_eq!(tree.len(), 1, "the fork stands alone");
    assert_eq!(
        tree[0].parent_id, None,
        "a fork is a root session: `parent_session_id` means sub-agent parent, and list_sessions \
             hides rows that have one"
    );
    assert_eq!(
        store
            .load_session_tree(source)
            .await
            .expect("source tree")
            .len(),
        2,
        "the source keeps its child"
    );
}

#[tokio::test]
async fn fork_overrides_replace_the_workspace() {
    let store = Store::for_test().await;
    let source = seeded_session(&store).await;

    let forked = store
        .fork_session_for_test(source, ForkOverrides {
            cwd: Some(PathBuf::from("/elsewhere")),
            additional_roots: Some(vec![PathBuf::from("/elsewhere/docs")]),
            token_id: Some("token-fingerprint".to_string()),
        })
        .await
        .expect("fork")
        .expect("source exists");

    let copy = store
        .session_info(forked)
        .await
        .expect("info")
        .expect("row");
    assert_eq!(copy.cwd, Some(PathBuf::from("/elsewhere")));
    assert_eq!(copy.additional_roots, vec![PathBuf::from(
        "/elsewhere/docs"
    )]);
    assert_eq!(
        token_of(&store, forked).await.as_deref(),
        Some("token-fingerprint")
    );
}

/// `Some(vec![])` means "activate no additional roots", which is what ACP's fork request sends
/// when `additionalDirectories` is omitted. It must not be confused with "inherit": both encode
/// to SQL NULL, so a `COALESCE` alone would resurrect the source's roots.
#[tokio::test]
async fn fork_can_override_additional_roots_to_empty() {
    let store = Store::for_test().await;
    let source = seeded_session(&store).await;

    let forked = store
        .fork_session_for_test(source, ForkOverrides {
            additional_roots: Some(Vec::new()),
            ..Default::default()
        })
        .await
        .expect("fork")
        .expect("source exists");

    let copy = store
        .session_info(forked)
        .await
        .expect("info")
        .expect("row");
    assert!(
        copy.additional_roots.is_empty(),
        "an explicit empty override must narrow the workspace, not inherit it"
    );
    assert_eq!(
        store
            .session_info(source)
            .await
            .expect("info")
            .expect("row")
            .additional_roots,
        vec![PathBuf::from("/work/shared")],
        "and it must not disturb the source"
    );
}

/// Several clients forking one session at once must each get a whole, distinct copy. The copy
/// spans three statements, so an interleaving that let a second fork observe the first's
/// half-built session would show up as a short or empty event log.
///
/// Every one of them probes the source, so this also proves that sibling forks wait behind one
/// another's copy rather than reading each other's probe as another process mid-turn.
#[tokio::test]
async fn concurrent_forks_of_one_source_each_get_a_complete_copy() {
    let store = Store::for_test().await;
    let source = seeded_session(&store).await;
    let expected = store.load_events(source).await.expect("source").len();

    let mut handles = Vec::new();
    for _ in 0..8 {
        let store = store.clone();
        handles.push(tokio::spawn(async move {
            store
                .fork_session_for_test(source, ForkOverrides::default())
                .await
                .expect("fork")
                .expect("source exists")
        }));
    }
    let mut ids = Vec::new();
    for handle in handles {
        ids.push(handle.await.expect("join"));
    }

    let unique: std::collections::HashSet<_> = ids.iter().collect();
    assert_eq!(
        unique.len(),
        ids.len(),
        "every fork must be its own session"
    );
    for id in &ids {
        assert_eq!(
            store.load_events(*id).await.expect("copy").len(),
            expected,
            "every concurrent fork must carry the whole conversation"
        );
    }
}

/// A fork is a root session, not a child, so deleting what it was forked from must not
/// take it with it. Had fork reused `parent_session_id` for lineage, the FK cascade would
/// destroy every fork the moment its source was deleted.
#[tokio::test]
async fn deleting_the_source_leaves_the_fork_intact() {
    let store = Store::for_test().await;
    let source = seeded_session(&store).await;
    let expected = store.load_events(source).await.expect("source").len();

    let forked = store
        .fork_session_for_test(source, ForkOverrides::default())
        .await
        .expect("fork")
        .expect("source exists");
    assert!(store.delete_session(source).await.expect("delete"));

    assert!(store.session_exists(forked).await.expect("exists"));
    assert_eq!(
        store.load_events(forked).await.expect("copy").len(),
        expected,
        "the fork keeps its own copy of the conversation"
    );
    assert_eq!(
        store
            .load_all_scratchpad_entries(forked)
            .await
            .expect("outputs")
            .len(),
        1,
    );
}

/// A fork's copy of an image is its own: the reference rows travel with the copied messages,
/// so deleting the source does not sweep the bytes, and the fork reads them under its own id.
#[tokio::test]
async fn a_fork_keeps_its_images_when_the_source_is_deleted() {
    use meka_base::{
        conversation::{Event, Message},
        image::ImageSource,
    };

    let store = Store::for_test().await;
    let source = seeded_session(&store).await;
    store
        .save_event(
            source,
            &Event::Append(Message::user_with_images("look", vec![
                ImageSource::Base64 {
                    media_type: "image/png".to_string(),
                    data: "aGVsbG8=".to_string(),
                },
            ])),
            None,
        )
        .await
        .expect("save");
    let hash = blobs::content_hash(b"hello");

    let forked = store
        .fork_session_for_test(source, ForkOverrides::default())
        .await
        .expect("fork")
        .expect("source exists");
    assert!(store.delete_session(source).await.expect("delete"));

    assert!(
        store
            .load_session_blob(forked, &hash)
            .await
            .expect("load")
            .is_some(),
        "the fork references the blob under its own message rows"
    );
    let mut events = store.load_events(forked).await.expect("events");
    store.inline_blobs(&mut events).await.expect("inline");
    let last = events.last().expect("the copied image turn");
    assert!(
        serde_json::to_string(last)
            .expect("serialize")
            .contains("aGVsbG8="),
        "and the bytes come back whole after the source is gone"
    );
}

/// Deleting a fork must sweep the rows it copied. A host that forks and cannot open the copy
/// relies on this to undo it; if the cascade missed, a failed fork would leave an orphaned
/// transcript with no session row pointing at it.
#[tokio::test]
async fn deleting_a_fork_removes_the_rows_it_copied() {
    let store = Store::for_test().await;
    let source = seeded_session(&store).await;
    let forked = store
        .fork_session_for_test(source, ForkOverrides::default())
        .await
        .expect("fork")
        .expect("source exists");

    assert!(store.delete_session(forked).await.expect("delete"));
    assert!(
        store.load_events(forked).await.expect("events").is_empty(),
        "the copied event log must go with the row"
    );
    assert!(
        store
            .load_all_scratchpad_entries(forked)
            .await
            .expect("outputs")
            .is_empty(),
        "and so must the copied scratchpad entries"
    );
    // The source is untouched by the fork's deletion.
    assert!(!store.load_events(source).await.expect("source").is_empty());
}

/// Forking a sub-agent gives another sub-agent, not a laundered root session.
///
/// A fork writing `NULL` into `parent_session_id` and omitting `subagent_spec_json` leaves a
/// copy that reads as a root session, which `meka_runtime::assembly::refuse_a_spawned_session` then
/// admits. That handed anyone with `sessions:w` -- or a shell, via `meka session fork` -- a
/// drivable copy of a sub-agent's whole conversation with no `[subagents]` denials, no memory
/// or instruction grants, and the host's permission, which is the escalation the refusal
/// exists to stop. The refusal is a boundary only while a copy cannot cross it.
///
/// Both arms, because carrying the columns unconditionally would be its own bug: a fork of an
/// ordinary session must stay a root session or `list_sessions` would hide every fork. `-c`
/// resumes the newest session it can actually drive, not merely the newest row.
///
/// A sub-agent's row is touched by its own turns, so a sub-agent still running when its
/// parent's turn ends -- which `agent_spawn`'s `background` parameter makes ordinary --
/// sorts above the session the user was last in. Picking it would dead-end on
/// `meka_runtime::assembly::refuse_a_spawned_session`'s refusal, with no way to ask for the next
/// one down.
///
/// The child is created second so it is unambiguously the newer row: without the filter this
/// returns it, which is the whole failure.
#[tokio::test]
async fn the_last_session_is_the_newest_one_a_host_can_drive() {
    let store = Store::for_test().await;
    let parent = store
        .create_session(None, "profile".to_string())
        .await
        .expect("a root session");
    let (sub_agent, _lock) = store
        .create_child_session_for_test(
            parent,
            None,
            Vec::new(),
            None,
            "read".to_string(),
            "profile".to_string(),
        )
        .await
        .expect("a sub-agent, written after its parent and so the newer row");
    assert_ne!(parent, sub_agent);

    assert_eq!(
        store.last_session_id(None).await.expect("read"),
        Some(parent),
        "a sub-agent is not resumable, so offering it to `-c` is offering a dead end"
    );
}

/// A rename moves the rows and the pinned spawn terms together, and only those: unpinned terms
/// gain no `profile`, and a root's absent terms stay absent.
#[tokio::test]
async fn renaming_a_profile_moves_rows_and_pinned_specs_together() {
    let store = Store::for_test().await;
    let root = store
        .create_session(None, "old".to_string())
        .await
        .expect("root");
    let (pinned, _lock) = store
        .create_child_session_for_test(
            root,
            None,
            Vec::new(),
            Some(r#"{"profile":"old"}"#.to_string()),
            "read".to_string(),
            "old".to_string(),
        )
        .await
        .expect("pinned");
    let (unpinned, _lock) = store
        .create_child_session_for_test(
            root,
            None,
            Vec::new(),
            Some("{}".to_string()),
            "read".to_string(),
            "old".to_string(),
        )
        .await
        .expect("unpinned");
    let other = store
        .create_session(None, "other".to_string())
        .await
        .expect("other");
    // What an import copies verbatim from an archive somebody edited: not JSON at all.
    let (malformed, _lock) = store
        .create_child_session_for_test(
            root,
            None,
            Vec::new(),
            Some("not json".to_string()),
            "read".to_string(),
            "old".to_string(),
        )
        .await
        .expect("malformed");

    let moved = store.rename_profile("old", "new").await.expect("rename");

    assert_eq!(
        moved.sessions.len(),
        4,
        "the root and all three children moved"
    );
    assert_eq!(moved.pins, [pinned], "the one pinned spec moved");
    assert_eq!(
        store
            .load_subagent_spec(malformed)
            .await
            .expect("read")
            .as_deref(),
        Some("not json"),
        "a spec that is not JSON neither blocks the rename nor changes"
    );
    for id in [root, pinned, unpinned, malformed] {
        assert_eq!(
            store.recorded_profile(id).await.expect("read").as_deref(),
            Some("new")
        );
    }
    assert_eq!(
        store
            .recorded_profile(other)
            .await
            .expect("read")
            .as_deref(),
        Some("other")
    );
    assert_eq!(
        store
            .load_subagent_spec(pinned)
            .await
            .expect("read")
            .as_deref(),
        Some(r#"{"profile":"new"}"#)
    );
    assert_eq!(
        store
            .load_subagent_spec(unpinned)
            .await
            .expect("read")
            .as_deref(),
        Some("{}")
    );
    assert_eq!(store.load_subagent_spec(root).await.expect("read"), None);
}

/// The rows `-c` and `session list` skip are the rows the refusal declines, not a near-miss.
///
/// A sub-agent exported alone and re-imported keeps `subagent_spec_json` and loses its parent
/// link, and `refuse_a_spawned_session` reads that row as a sub-agent -- correctly, since
/// nothing else can reconstruct the tools and level it ran under. A filter keyed on the
/// parent alone therefore disagreed with the refusal about the same row, which is worse
/// than either answer: `-c` offered the orphan, printed `Resuming session:`, and then
/// declined it, *permanently*, because no later session can outrank a row that is always
/// the newest thing in the store. The list did the mirror of it, presenting the orphan as a
/// root session while the refusal's own text told the reader to pass `--include-children`
/// to see it.
///
/// Written through the connection rather than by exporting and importing, because what is
/// under test is the shape, not the route to it: [`Store::spawn_terms`] and
/// [`spawned_session_sql`] have to agree about a row holding spawn terms and no parent,
/// however it came to exist.
#[tokio::test]
async fn an_imported_worker_is_a_worker_to_every_filter() {
    let store = Store::for_test().await;
    let drivable = store
        .create_session(None, "profile".to_string())
        .await
        .expect("a root session");
    let orphan = store
        .create_session(None, "profile".to_string())
        .await
        .expect("a second row, newer, which the import will turn into a sub-agent");
    store
        .connection
        .call(move |connection| {
            connection.execute(
                "UPDATE sessions SET subagent_spec_json = ?2 WHERE id = ?1",
                rusqlite::params![orphan.to_string(), "{\"tools\":[]}"],
            )
        })
        .await
        .expect("plant the spawn terms an import would copy");

    assert_eq!(
        store
            .spawn_terms(orphan)
            .await
            .expect("read")
            .map(|terms| terms.parent),
        Some(None),
        "spawn terms with no parent are still spawn terms"
    );
    assert!(
        store.spawn_terms(drivable).await.expect("read").is_none(),
        "and an ordinary session must not be caught by the same rule"
    );

    assert_eq!(
        store.last_session_id(None).await.expect("read"),
        Some(drivable),
        "`-c` has to skip the orphan and reach the session it can actually drive"
    );

    let (listed, _) = store
        .list_sessions(50, None, &SessionFilter::default())
        .await
        .expect("list");
    let ids: Vec<Uuid> = listed.iter().map(|row| row.id).collect();
    assert!(
        ids.contains(&drivable) && !ids.contains(&orphan),
        "the default listing is the drivable ones: {ids:?}"
    );
    let (with_children, _) = store
        .list_sessions(50, None, &SessionFilter {
            include_children: true,
            ..Default::default()
        })
        .await
        .expect("list");
    assert!(
        with_children.iter().any(|row| row.id == orphan),
        "and `--include-children` is where the refusal says to look for it"
    );
}

#[tokio::test]
async fn a_fork_of_a_worker_is_a_worker() {
    let store = Store::for_test().await;
    let parent = store
        .create_session(None, "profile".to_string())
        .await
        .expect("a root session");
    let (sub_agent, lock) = store
        .create_child_session_for_test(
            parent,
            None,
            Vec::new(),
            Some("{\"tools\":[]}".to_string()),
            "read".to_string(),
            "profile".to_string(),
        )
        .await
        .expect("a sub-agent of that session");
    // Released, as it is once the parent stops running the sub-agent: a fork probes its source,
    // and a sub-agent its parent is still driving is refused like any session being written.
    drop(lock);

    let forked_worker = store
        .fork_session_for_test(sub_agent, ForkOverrides::default())
        .await
        .expect("fork")
        .expect("the sub-agent exists");
    let info = store
        .session_info(forked_worker)
        .await
        .expect("read")
        .expect("the copy exists");
    assert_eq!(
        info.parent_id,
        Some(parent),
        "a fork of a sub-agent is a sibling under the same parent, which is what keeps it \
             undrivable by a host"
    );
    assert_eq!(
        store
            .load_subagent_spec(forked_worker)
            .await
            .expect("read the copy's spec"),
        Some("{\"tools\":[]}".to_string()),
        "and it carries the terms it was spawned under, or `agent_followup` would rebuild it \
             as something it never was"
    );

    let forked_root = store
        .fork_session_for_test(parent, ForkOverrides::default())
        .await
        .expect("fork")
        .expect("the parent exists");
    assert_eq!(
        store
            .session_info(forked_root)
            .await
            .expect("read")
            .expect("the copy exists")
            .parent_id,
        None,
        "a fork of an ordinary session stays a root session; inventing a parent would hide every \
             fork from `meka session list`"
    );
}

#[tokio::test]
async fn fork_of_an_unknown_session_is_none() {
    let store = Store::for_test().await;
    assert!(
        store
            .fork_session_for_test(Uuid::new_v4(), ForkOverrides::default())
            .await
            .expect("fork")
            .is_none(),
        "callers map None to their own not-found shape rather than parsing an error"
    );
}

/// Drift guard for [`Store::fork_session_locked`], whose `INSERT ... SELECT` names every
/// column explicitly. A new column silently omitted there would be dropped from every fork,
/// which is exactly how `additional_roots` came to be lost by export/import. If this fails,
/// decide whether the new column should be copied, reset, or overridden, then update both the
/// fork statement and this list.
#[tokio::test]
async fn fork_copies_every_session_column() {
    let store = Store::for_test().await;
    let columns = store
        .connection
        .call(|connection| {
            let mut statement =
                connection.prepare("SELECT name FROM pragma_table_info('sessions')")?;
            let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
            rows.collect::<rusqlite::Result<Vec<String>>>()
        })
        .await
        .expect("read schema");

    assert_eq!(columns, vec![
        "id",
        "created_at",
        "updated_at",
        "parent_session_id",
        "working_directory",
        "permission",
        "capabilities_json",
        "token_id",
        "additional_workspace_directories_json",
        // Copied by a fork, together with `parent_session_id`: a fork of a sub-agent is a
        // sibling under the same parent, and a copy that dropped either would be a drivable
        // sub-agent with no spawn terms. See `fork_session_locked`'s doc comment.
        "subagent_spec_json",
        "turns",
        "input_tokens",
        "output_tokens",
        "cache_creation_input_tokens",
        "cache_read_input_tokens",
        "redactions",
        "redacted_images",
        "redacted_bytes",
        // Last, and after the stats, because a migration appended it and the fresh path
        // replays that same step rather than creating the column inline, so both
        // orders agree.
        //
        // Copied by a fork: a fork continues the same conversation and so has to keep running
        // on the same thing. Resetting it would make forking one more door that switches
        // profile without saying so.
        "profile",
        // Copied by a fork for the same reason `permission` is: the copy continues under the
        // terms the source was running on.
        "approvals",
        // Copied by a fork: the copy holds the same conversation, so it starts as full as the
        // source was, and its first turn is checked against that rather than an estimate.
        "context_tokens",
        // Copied by a fork: the label names the conversation, which the copy holds too.
        "title",
        // Reset by a fork: a pin is the user's choice about one session, and the copy is a
        // new one they have not made it about.
        "pinned_at",
        // Copied by a fork: the copy continues numbering its turns where the source stood.
        "prompt_index",
        "turn_index",
        // Copied by a fork: the copy continues the conversation in the same project, seeing
        // the memories the source saw.
        "project",
        // Set by a fork, to unfinished while its rows are copied and whole after: never the
        // source's, which is whole when it is forked.
        "incomplete",
        // Copied by a fork: the copy holds the conversation that called them.
        "tools_used",
    ]);
}

/// The sibling of `fork_copies_every_session_column`, for the door that had no such guard and
/// was therefore the one that forgot: `import_sessions` wrote no profile at all, so every
/// imported session landed on the empty profile no configuration can name, and the resume hint
/// the command printed named a session that could not resume.
#[tokio::test]
async fn import_writes_the_sessions_profile() {
    let store = Store::for_test().await;
    let id = Uuid::new_v4();
    store
        .import_sessions(
            vec![ImportSessionRecord {
                new_id: id,
                new_parent_id: None,
                created_at: chrono::Utc::now().to_rfc3339(),
                cwd: None,
                permission: meka_base::permission::Permission::Read,
                approvals: false,
                capabilities_json: None,
                additional_roots: Vec::new(),
                subagent_spec_json: None,
                profile: "work".to_string(),
                project: String::new(),
                title: None,
                pinned_at: None,
                stats: meka_base::stats::SessionStatsSnapshot::default(),
                turns: Vec::new(),
                events: Vec::new(),
                scratchpad_entries: Vec::new(),
            }],
            Vec::new(),
        )
        .await
        .expect("import");

    assert_eq!(
        store.recorded_profile(id).await.expect("read"),
        Some("work".to_string())
    );
}

/// An import plans against the projects the store had when it read them, and a project removed
/// before the import writes is refused in the planner's own words, with no row written: a row
/// naming a project the store lacks is a session every resume and every turn refuses.
#[tokio::test]
async fn an_import_refuses_a_project_removed_after_its_plan_and_writes_no_row() {
    let store = Store::for_test().await;
    store.add_project("garden").await.expect("the project");
    let archive: crate::export::SessionExport = serde_json::from_value(serde_json::json!({
        "format_version": crate::export::SESSION_EXPORT_FORMAT_VERSION_FOR_TEST,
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
            "profile": "work",
            "project": "garden",
            "stats": meka_base::stats::SessionStatsSnapshot::default(),
            "turns": [],
            "events": [],
            "scratchpad_entries": {},
        }],
        "blobs": [],
    }))
    .expect("a well-formed archive");
    let plan = crate::export::plan_import(archive, crate::export::ImportInstallation {
        projects: store.project_names().await.expect("the projects"),
        ..crate::export::ImportInstallation::for_test()
    })
    .expect("the archive's project is the store's when it is planned");

    store
        .remove_project("garden")
        .await
        .expect("nothing is on the project yet");
    let refused = store
        .import_sessions(plan.records, plan.blobs)
        .await
        .expect_err("the project is gone by the time the rows are written");
    assert!(
        matches!(
            &refused,
            MekaError::ImportNamesUnknownProject { name, .. } if name == "garden"
        ),
        "refused as the planner refuses it: {refused:?}"
    );
    assert!(
        store
            .session_info(plan.root_new_id)
            .await
            .expect("read")
            .is_none(),
        "no row is written"
    );
}

/// A session is not created on a project the store lacks, whatever its door asked before the
/// write: the question is asked in the write's own transaction, so a removal landing after the
/// door's check cannot leave a row that refuses to open.
#[tokio::test]
async fn a_session_is_not_created_on_a_project_the_store_lacks() {
    let store = Store::for_test().await;
    let mut claimed = None;
    let created = store
        .create_session_locked(
            None,
            "read".to_string(),
            false,
            None,
            None,
            "profile",
            "garden".to_string(),
            |id| claimed = Some(id),
        )
        .await;
    let Err(refused) = created else {
        panic!("a session on a project the store lacks is created");
    };
    assert!(
        matches!(&refused, MekaError::UnknownProject { name, .. } if name == "garden"),
        "refused as a door refuses the name: {refused:?}"
    );
    let id = claimed.expect("the id was claimed ahead of the write");
    assert!(
        store.session_info(id).await.expect("read").is_none(),
        "no row is written"
    );
}

/// A sub-agent's row is not written on a project the store lacks: the name is its parent agent's
/// live one, which a rename made by another process leaves behind until the parent's next turn.
/// Refused as a created session is, with no row and no claim left under the id.
#[tokio::test]
async fn a_sub_agent_is_not_created_on_a_project_the_store_lacks() {
    let store = Store::for_test().await;
    let parent = store
        .create_session(None, "profile")
        .await
        .expect("the parent");
    let mut claimed = None;
    let created = store
        .create_child_session(
            parent,
            None,
            Vec::new(),
            None,
            "read".to_string(),
            "profile".to_string(),
            "garden".to_string(),
            |id| claimed = Some(id),
        )
        .await;
    let Err(refused) = created else {
        panic!("a sub-agent on a project the store lacks is created");
    };
    assert!(
        matches!(&refused, MekaError::UnknownProject { name, .. } if name == "garden"),
        "refused as a door refuses the name: {refused:?}"
    );
    let id = claimed.expect("the id was claimed ahead of the write");
    assert!(
        store.session_info(id).await.expect("read").is_none(),
        "no row is written"
    );
    assert!(
        !store.lock_dir.join(format!("{id}.lock")).exists(),
        "and the claim's file goes with it"
    );
}

/// A session is not moved onto a project the store lacks, and nothing else the same patch
/// carries is written either: one refused write, for the reason a created one is refused.
#[tokio::test]
async fn a_session_is_not_moved_onto_a_project_the_store_lacks() {
    let store = Store::for_test().await;
    let id = store
        .create_session(None, "profile")
        .await
        .expect("a session on no project");
    let before = store.session_info(id).await.expect("read").expect("row");
    let refused = store
        .update_session(id, SessionPatch {
            project: Some("garden".to_string()),
            title: Some(Some("moved".to_string())),
            ..SessionPatch::default()
        })
        .await
        .expect_err("a move onto a project the store lacks");
    assert!(
        matches!(&refused, MekaError::UnknownProject { name, .. } if name == "garden"),
        "refused as a door refuses the name: {refused:?}"
    );
    let row = store.session_info(id).await.expect("read").expect("row");
    assert_eq!(row.project, "", "the row stays on no project");
    assert_eq!(
        (row.title, row.updated_at),
        (before.title, before.updated_at),
        "and nothing else the patch carries is written"
    );
}

/// A `PATCH /v1/sessions/{id}` naming a profile moves the row in the same statement that
/// carries permission and cwd, so a client that changed all three cannot end up with a session
/// that took some of them.
#[tokio::test]
async fn moving_a_session_atomically_rewrites_its_profile() {
    let store = Store::for_test().await;
    let created = store
        .create_session(Some(PathBuf::from("/work/old")), "alpha".to_string())
        .await
        .expect("create");

    store
        .update_session(created, SessionPatch {
            permission: Some(meka_base::permission::Permission::Workspace),
            approvals: Some(true),
            cwd: Some(PathBuf::from("/work/new")),
            profile: Some("beta".to_string()),
            project: None,
            roots: None,
            title: None,
            pinned: None,
        })
        .await
        .expect("move the session");

    let row = store
        .session_info(created)
        .await
        .expect("info")
        .expect("row");
    assert_eq!(row.profile, "beta");
    assert_eq!(
        row.permission,
        Some(meka_base::permission::Permission::Workspace)
    );
    assert!(row.approvals);
    assert_eq!(row.cwd, Some(PathBuf::from("/work/new")));
}

/// Every column the one writer moves bumps `updated_at`, roots included.
///
/// Roots were the exception, on the theory that activating them is how a session is opened
/// rather than activity in it. A column that moves without the timestamp is invisible to every
/// reader keyed on it, and a door that wants no bump sends nothing.
#[tokio::test]
async fn every_patched_column_bumps_updated_at_roots_included() {
    let store = Store::for_test().await;
    let id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create");
    let aged = "2020-01-01T00:00:00+00:00";
    for patch in [
        SessionPatch {
            roots: Some(vec![PathBuf::from("/work/shared")]),
            ..Default::default()
        },
        SessionPatch {
            permission: Some(meka_base::permission::Permission::Unrestricted),
            ..Default::default()
        },
        SessionPatch {
            approvals: Some(true),
            ..Default::default()
        },
        SessionPatch {
            cwd: Some(PathBuf::from("/work/elsewhere")),
            ..Default::default()
        },
        SessionPatch {
            profile: Some("other".to_string()),
            ..Default::default()
        },
    ] {
        store
            .set_session_updated_at_for_test(id, aged)
            .await
            .expect("age the row");
        let described = patch.to_string();
        store.update_session(id, patch).await.expect("patch");
        let row = store.session_info(id).await.expect("info").expect("row");
        assert_ne!(
            row.updated_at, aged,
            "writing {described} must move updated_at"
        );
    }

    // And nothing at all leaves it alone.
    store
        .set_session_updated_at_for_test(id, aged)
        .await
        .expect("age the row");
    store
        .update_session(id, SessionPatch::default())
        .await
        .expect("an empty patch");
    let row = store.session_info(id).await.expect("info").expect("row");
    assert_eq!(row.updated_at, aged, "an empty patch is not a write");
}

#[tokio::test]
async fn sessions_on_a_profile_are_counted_for_the_removal_warning() {
    let store = Store::for_test().await;
    for profile in ["work", "work", "side"] {
        store
            .create_session(None, profile.to_string())
            .await
            .expect("create");
    }
    assert_eq!(
        store
            .count_sessions_on_profile("work")
            .await
            .expect("count"),
        2
    );
    assert_eq!(
        store
            .count_sessions_on_profile("gone")
            .await
            .expect("count"),
        0
    );
}

/// The count is what `meka profile remove` warns with, beside advice that only applies to a
/// root session. A sub-agent row copies its parent's binding, so counting children made
/// the warning cite a number many times what `meka session list` shows.
#[tokio::test]
async fn a_profile_count_leaves_out_the_workers_a_session_spawned() {
    let store = Store::for_test().await;
    let parent = store
        .create_session(None, "work".to_string())
        .await
        .expect("create parent");
    for _ in 0..3 {
        // On the parent's own profile, which is what makes this test mean anything: created on
        // a different one, `provider = ?1` excludes them by itself and the spawn filter is
        // never consulted. It said "on the parent's profile" while doing the opposite, so
        // deleting the filter outright left the suite green.
        let (_id, lock) = store
            .create_child_session_for_test(
                parent,
                None,
                Vec::new(),
                None,
                "read".to_string(),
                "work".to_string(),
            )
            .await
            .expect("spawn a sub-agent");
        lock.expect("claim the sub-agent's lock");
    }
    // And an imported sub-agent, which holds spawn terms and no parent link. A parent-only
    // filter counts this row, and it is one a user cannot act on: `profile remove`
    // warns how many sessions it would strand, and this is not one of them.
    let orphan = store
        .create_session(None, "work".to_string())
        .await
        .expect("create the row an import would write");
    store
        .connection
        .call(move |connection| {
            connection.execute(
                "UPDATE sessions SET subagent_spec_json = ?2 WHERE id = ?1",
                rusqlite::params![orphan.to_string(), "{\"tools\":[]}"],
            )
        })
        .await
        .expect("plant the spawn terms an import would copy");

    assert_eq!(
        store
            .count_sessions_on_profile("work")
            .await
            .expect("count"),
        1,
        "sub-agents on the parent's profile are not more sessions to move, however they got here"
    );
}

/// A spawn against a parent that is gone must fail, not hand back an id with no row behind it.
///
/// The statement is an `INSERT … SELECT` even though the child is now *told* its provider
/// rather than copying it, and this is why: that form selects nothing and succeeds where the
/// `VALUES` it replaced was refused by `parent_session_id`'s foreign key. Unchecked, the model
/// is told about a sub-agent
/// that does not exist, a lock file is held for it, and the failure resurfaces as a raw
/// constraint violation on the sub-agent's first saved message.
#[tokio::test]
async fn spawning_from_a_session_that_is_gone_is_refused() {
    let store = Store::for_test().await;
    let Err(error) = store
        .create_child_session_for_test(
            Uuid::new_v4(),
            None,
            Vec::new(),
            None,
            "read".to_string(),
            "test-profile".to_string(),
        )
        .await
    else {
        panic!("a missing parent must refuse the spawn");
    };
    assert!(
        error.to_string().contains("no longer exists"),
        "the refusal must name what went wrong: {error}"
    );
}

#[tokio::test]
async fn additional_roots_round_trip_through_the_database() {
    let store = Store::for_test().await;
    let id = store
        .create_session(
            Some(PathBuf::from("/work/main")),
            "test-profile".to_string(),
        )
        .await
        .expect("create session");

    // A fresh session has none: the column starts NULL.
    let summary = store.session_info(id).await.expect("info").expect("row");
    assert!(summary.additional_roots.is_empty());

    let roots = vec![PathBuf::from("/work/shared"), PathBuf::from("/work/docs")];
    store
        .update_session(id, SessionPatch {
            roots: Some(roots.clone()),
            ..Default::default()
        })
        .await
        .expect("store roots");
    let summary = store.session_info(id).await.expect("info").expect("row");
    assert_eq!(summary.additional_roots, roots);

    // `session/list` reports the same set, since that is what a client rebuilds a workspace
    // from when picking a session out of its history.
    let (listed, _cursor) = store
        .list_sessions(10, None, &SessionFilter::default())
        .await
        .expect("list");
    let row = listed
        .iter()
        .find(|row| row.id == id)
        .expect("session should be listed");
    assert_eq!(row.additional_roots, roots);
}

/// Load and resume carry the complete resulting list, so an empty one clears rather than
/// merges: reopening a session from a window that no longer has the second folder has to
/// narrow the session, not silently keep searching a folder the user removed.
#[tokio::test]
async fn empty_additional_roots_clears_the_stored_list() {
    let store = Store::for_test().await;
    let id = store
        .create_session(
            Some(PathBuf::from("/work/main")),
            "test-profile".to_string(),
        )
        .await
        .expect("create session");
    store
        .update_session(id, SessionPatch {
            roots: Some(vec![PathBuf::from("/work/shared")]),
            ..Default::default()
        })
        .await
        .expect("store roots");

    store
        .update_session(id, SessionPatch {
            roots: Some(Vec::new()),
            ..Default::default()
        })
        .await
        .expect("clear roots");

    let summary = store.session_info(id).await.expect("info").expect("row");
    assert!(
        summary.additional_roots.is_empty(),
        "an empty list must clear, not merge"
    );
}

/// Unparseable JSON must not make a session unloadable. Like NULL it means a single root, which
/// is what such a session is anyway.
#[test]
fn decode_additional_roots_fails_soft() {
    assert!(decode_additional_roots(None).is_empty());
    assert!(decode_additional_roots(Some("not json")).is_empty());
    assert_eq!(decode_additional_roots(Some(r#"["/a","/b"]"#)), vec![
        PathBuf::from("/a"),
        PathBuf::from("/b"),
    ]);
}

/// Persist one of every event variant via `save_event` and read it back through `load_events`.
/// Verifies the encoding/decoding round trip, including the JSON envelope used for
/// `CompactBoundary`, matches the in-memory shape.
#[tokio::test]
async fn save_and_load_events_round_trip() {
    use meka_base::conversation::{ContentBlock, Event, Message, Role, ToolResultContent};

    let store = Store::for_test().await;
    let sid = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create session");

    let user_event = Event::Append(Message::user("hello"));
    let assistant_event = Event::Append(Message {
        role: Role::Assistant,
        content: vec![
            ContentBlock::Text {
                text: "thinking aloud".to_string(),
                provider_fields: None,
            },
            ContentBlock::ToolUse {
                id: "u1".to_string(),
                name: "file_read".to_string(),
                input: serde_json::json!({"path": "/tmp/x"}),
                unparsed: None,
                provider_fields: None,
            },
        ],
        provider_fields: None,
    });
    let tool_result_event = Event::Append(Message {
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
    });
    let snapshot: std::collections::BTreeSet<String> =
        ["mcp__notion__fetch".to_string()].into_iter().collect();
    let boundary_event = Event::CompactBoundary {
        summary: Message::user("[summary]"),
        replaced_count: 3,
        record: meka_base::conversation::CompactionRecord::for_test(),
        loaded_tools_snapshot: snapshot,
        checklist_snapshot: Default::default(),
    };

    let repair_event = Event::Repair {
        replaced_count: 2,
        messages: vec![Message::assistant_text("[degraded]")],
    };

    for event in [
        &user_event,
        &assistant_event,
        &tool_result_event,
        &boundary_event,
        &repair_event,
    ] {
        store
            .save_event(sid, event, None)
            .await
            .expect("save event");
    }

    let loaded = store.load_events(sid).await.expect("load events");
    assert_eq!(loaded.len(), 5);

    match &loaded[0] {
        Event::Append(m) => assert_eq!(m.text_content(), "hello"),
        _ => panic!("expected user Append"),
    }
    match &loaded[1] {
        Event::Append(m) => {
            assert_eq!(m.role, Role::Assistant);
            assert_eq!(m.content.len(), 2);
            assert!(matches!(&m.content[1], ContentBlock::ToolUse { id, .. } if id == "u1"));
        }
        _ => panic!("expected assistant Append"),
    }
    match &loaded[2] {
        Event::Append(m) => {
            assert_eq!(m.role, Role::User);
            assert!(matches!(
                &m.content[0],
                ContentBlock::ToolResult { tool_use_id, .. } if tool_use_id == "u1"
            ));
        }
        _ => panic!("expected tool_results Append"),
    }
    match &loaded[3] {
        Event::CompactBoundary {
            replaced_count,
            loaded_tools_snapshot,
            summary,
            ..
        } => {
            assert_eq!(*replaced_count, 3);
            assert!(loaded_tools_snapshot.contains("mcp__notion__fetch"));
            assert_eq!(summary.text_content(), "[summary]");
        }
        _ => panic!("expected CompactBoundary"),
    }
    match &loaded[4] {
        Event::Repair {
            replaced_count,
            messages,
        } => {
            assert_eq!(*replaced_count, 2);
            assert_eq!(messages.len(), 1);
            assert_eq!(messages[0].text_content(), "[degraded]");
        }
        _ => panic!("expected Repair"),
    }
}

/// A user turn carrying an input image is persisted under the `user_blocks` kind as full JSON
/// so the image survives the round trip, while a text-only user turn still stores as plaintext
/// under `user` (keeping `list_sessions`'s title intact).
#[tokio::test]
async fn user_input_image_round_trips_via_user_blocks_role() {
    use meka_base::{
        conversation::{ContentBlock, Event, Message, Role},
        image::ImageSource,
    };

    let store = Store::for_test().await;
    let sid = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create session");

    let image = ImageSource::Base64 {
        media_type: "image/png".to_string(),
        data: "aGVsbG8=".to_string(),
    };
    let image_event = Event::Append(Message::user_with_images("look at this", vec![image]));
    let text_event = Event::Append(Message::user("plain text only"));
    store
        .save_event(sid, &image_event, None)
        .await
        .expect("save image event");
    store
        .save_event(sid, &text_event, None)
        .await
        .expect("save text event");

    // Every person's message is its blocks, an image among them or not.
    let rows = store
        .load_messages(sid, RowRange::All)
        .await
        .expect("load messages");
    assert_eq!(rows[0].kind, "user_blocks");
    assert_eq!(rows[1].kind, "user_blocks");
    assert_eq!(
        rows[1].content,
        r#"[{"type":"text","text":"plain text only"}]"#
    );

    // The row holds a reference rather than the bytes, and the bytes come back on hydration.
    assert!(
        rows[0].content.contains("\"type\":\"blob\""),
        "the image should rest as a blob reference: {}",
        rows[0].content
    );
    let mut loaded = store.load_events(sid).await.expect("load events");
    store
        .inline_blobs(&mut loaded)
        .await
        .expect("inline the blob");
    match &loaded[0] {
        Event::Append(message) => {
            assert_eq!(message.role, Role::User);
            assert_eq!(message.content.len(), 2);
            assert!(matches!(
                &message.content[0],
                ContentBlock::Text { text, .. } if text == "look at this"
            ));
            assert!(matches!(
                &message.content[1],
                ContentBlock::Image { source }
                    if source.base64_data() == Some("aGVsbG8=")
                        && source.media_type() == "image/png"
            ));
        }
        other => panic!("expected user Append, got {other:?}"),
    }
    match &loaded[1] {
        Event::Append(message) => assert_eq!(message.text_content(), "plain text only"),
        other => panic!("expected user Append, got {other:?}"),
    }
}

/// The `user_blocks` and `assistant` kinds are what `encode_event_for_db` writes for an
/// `Event::Append`, so `load_events` must hand every such row back as one: this is the primary
/// live path through the decoder, not a fallback.
#[tokio::test]
async fn load_events_decodes_stored_append_rows() {
    use meka_base::conversation::Event;

    let store = Store::for_test().await;
    let sid = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create session");

    // Written by hand rather than through `save_event`, so what is under test is the decoder
    // alone: nothing here would notice the encoder changing which kind it writes.
    // `user_input_image_round_trips_via_user_blocks_role` is the test that closes that
    // loop.
    store
        .save_event(
            sid,
            &meka_base::conversation::Event::Append(meka_base::conversation::Message::user(
                "first",
            )),
            None,
        )
        .await
        .expect("save user");
    let assistant_blocks = serde_json::json!([
        {"type": "text", "text": "answer"}
    ])
    .to_string();
    store
        .save_message(sid, "assistant", &assistant_blocks)
        .await
        .expect("save assistant");

    let events = store.load_events(sid).await.expect("load events");
    assert_eq!(events.len(), 2);
    assert!(events.iter().all(|e| matches!(e, Event::Append(_))));
}

/// The conversation a resume runs on has its images' bytes back and no assistant message a
/// crash left with an unanswered `tool_use`.
#[tokio::test]
async fn a_loaded_conversation_inlines_the_views_images_and_drops_orphans() {
    use meka_base::{
        conversation::{ContentBlock, Event, Message, Role},
        image::ImageSource,
    };

    let store = Store::for_test().await;
    let sid = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create session");
    // The PNG signature, so the repair for mismatched bytes has nothing to say.
    let png = "iVBORw0KGgo=";
    let image = ImageSource::Base64 {
        media_type: "image/png".to_string(),
        data: png.to_string(),
    };
    for event in [
        Event::CompactBoundary {
            summary: Message::user("[summary]"),
            replaced_count: 4,
            record: meka_base::conversation::CompactionRecord::for_test(),
            loaded_tools_snapshot: Default::default(),
            checklist_snapshot: Default::default(),
        },
        Event::Append(Message::user_with_images("look", vec![image])),
        Event::Append(Message {
            role: Role::Assistant,
            content: vec![ContentBlock::ToolUse {
                id: "u9".to_string(),
                name: "file_read".to_string(),
                input: serde_json::json!({"path": "/tmp/x"}),
                unparsed: None,
                provider_fields: None,
            }],
            provider_fields: None,
        }),
    ] {
        store
            .save_event(sid, &event, None)
            .await
            .expect("save event");
    }
    assert_eq!(store.blob_count().await.expect("count"), 1);

    let conversation = store
        .load_conversation(sid)
        .await
        .expect("load")
        .conversation;
    let view = conversation.as_slice();
    assert_eq!(
        view.len(),
        2,
        "summary and the prompt; the orphan is gone: {view:?}"
    );
    assert!(
        view.iter().all(|message| message.role == Role::User),
        "{view:?}"
    );
    assert!(
        view[1].content.iter().any(|block| matches!(
            block,
            ContentBlock::Image { source: ImageSource::Base64 { data, .. } } if data == png
        )),
        "the image comes back with its bytes: {:?}",
        view[1]
    );
}

/// A row with an unknown kind should be skipped (with a warning) so a future schema bump that
/// adds new event variants doesn't crash older binaries reading newer DBs.
#[tokio::test]
async fn load_events_skips_unknown_role() {
    let store = Store::for_test().await;
    let sid = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create session");
    store
        .save_event(
            sid,
            &meka_base::conversation::Event::Append(meka_base::conversation::Message::user("real")),
            None,
        )
        .await
        .expect("save real row");
    store
        .save_message(sid, "future_event_kind", "{}")
        .await
        .expect("save unknown row");
    let events = store.load_events(sid).await.expect("load events");
    assert_eq!(events.len(), 1);
}

#[tokio::test]
async fn a_created_session_exists() {
    let store = Store::for_test().await;
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("failed to create session");
    assert!(
        store
            .session_exists(session_id)
            .await
            .expect("failed to check")
    );
}

/// The occupancy is `None` until a turn records it, so a resume of a row nothing has recorded
/// on falls back to its estimate rather than reading a zero as a measurement.
#[tokio::test]
async fn the_context_occupancy_persists_and_is_absent_until_recorded() {
    let store = Store::for_test().await;
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create session");
    assert_eq!(
        store.load_context_tokens(session_id).await.expect("load"),
        None
    );
    store
        .save_context_tokens(session_id, 123_456)
        .await
        .expect("save");
    assert_eq!(
        store.load_context_tokens(session_id).await.expect("load"),
        Some(123_456)
    );
    assert_eq!(
        store
            .load_context_tokens(Uuid::new_v4())
            .await
            .expect("load"),
        None,
        "an unknown row reads as nothing recorded, not as an error"
    );

    // A fork holds the same conversation, so it starts as full as its source.
    let (fork, _lock) = store
        .fork_session_locked(
            session_id,
            ForkOverrides::default(),
            SourceLock::Probe,
            |_| {},
        )
        .await
        .expect("fork")
        .expect("the source exists");
    assert_eq!(
        store.load_context_tokens(fork).await.expect("load"),
        Some(123_456)
    );

    // A rewind drops turns the number counted, so the row forgets it.
    let mut conversation = meka_base::conversation::Conversation::new();
    conversation.append(meka_base::conversation::Message::user("a question"));
    conversation.append(meka_base::conversation::Message::assistant_text(
        "an answer",
    ));
    let rewind = conversation.rewind(1).expect("one turn to drop");
    store
        .save_rewind(session_id, &rewind)
        .await
        .expect("save rewind");
    assert_eq!(
        store.load_context_tokens(session_id).await.expect("load"),
        None
    );
}

#[tokio::test]
async fn session_stats_persist_round_trip() {
    let store = Store::for_test().await;
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create session");

    // A fresh row starts at all-zero (columns default to 0).
    let fresh = store
        .load_session_stats(session_id)
        .await
        .expect("load fresh");
    assert_eq!(fresh.turns, 0);
    assert_eq!(fresh.input_tokens, 0);

    let snapshot = meka_base::stats::SessionStatsSnapshot {
        turns: 5,
        turn_position: Some(meka_base::stats::TurnPosition {
            prompt_index: 4,
            turn_index: 5,
        }),
        input_tokens: 100,
        output_tokens: 50,
        cache_creation_input_tokens: 10,
        cache_read_input_tokens: 200,
        redactions: 2,
        redacted_images: 3,
        redacted_bytes: 4096,
        tools_used: vec![
            meka_base::stats::ToolUsed {
                name: "file_read".to_string(),
                mcp: false,
            },
            meka_base::stats::ToolUsed {
                name: "mcp__kv__fetch".to_string(),
                mcp: true,
            },
        ],
    };
    assert!(fresh.tools_used.is_empty(), "a fresh row names no tool");
    store
        .save_session_stats(session_id, &snapshot)
        .await
        .expect("save stats");

    let loaded = store
        .load_session_stats(session_id)
        .await
        .expect("load stats");
    assert_eq!(loaded.turns, 5);
    assert_eq!(loaded.input_tokens, 100);
    assert_eq!(loaded.output_tokens, 50);
    assert_eq!(loaded.cache_creation_input_tokens, 10);
    assert_eq!(loaded.cache_read_input_tokens, 200);
    assert_eq!(loaded.redactions, 2);
    assert_eq!(loaded.redacted_images, 3);
    assert_eq!(loaded.redacted_bytes, 4096);
    assert_eq!(loaded.tools_used, snapshot.tools_used);

    // An unknown session id is not an error; it reads as all-zero.
    let unknown = store
        .load_session_stats(uuid::Uuid::new_v4())
        .await
        .expect("load unknown");
    assert_eq!(unknown.turns, 0);
    // A session that numbers nothing holds NULL in both columns and comes back that way.
    store
        .save_session_stats(session_id, &meka_base::stats::SessionStatsSnapshot {
            turn_position: None,
            ..snapshot.clone()
        })
        .await
        .expect("save unnumbered");
    let unnumbered = store
        .load_session_stats(session_id)
        .await
        .expect("load unnumbered");
    assert_eq!(unnumbered.turn_position, None);
    assert_eq!(unnumbered.turns, 5);
}

/// A row this build cannot read is said once, whichever reader meets it first: the screen's
/// page read and a resume's hydration share the record.
#[tokio::test]
async fn an_unreadable_row_is_warned_about_once_across_readers() {
    let store = Store::for_test().await;
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("failed to create session");
    store
        .save_message(session_id, "unknown_future_kind", "{}")
        .await
        .expect("seed");
    let page = store
        .log_page_before(session_id, None, 10)
        .await
        .expect("page");
    assert!(page.is_empty(), "the row is dropped: {page:#?}");
    assert_eq!(
        meka_base::sync::lock(&store.warned_rows).len(),
        1,
        "the page read said it"
    );
    let events = store.load_events(session_id).await.expect("events");
    assert!(events.is_empty());
    assert_eq!(
        meka_base::sync::lock(&store.warned_rows).len(),
        1,
        "hydration met the row the page read had said"
    );
    // And the other way round: hydration first, then the page.
    let other = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("failed to create session");
    store
        .save_message(other, "unknown_future_kind", "{}")
        .await
        .expect("seed");
    store.load_events(other).await.expect("events");
    assert_eq!(
        meka_base::sync::lock(&store.warned_rows).len(),
        2,
        "hydration said it"
    );
    store.log_page_before(other, None, 10).await.expect("page");
    assert_eq!(
        meka_base::sync::lock(&store.warned_rows).len(),
        2,
        "the page read met the row hydration had said"
    );
}

#[test]
fn a_row_is_warned_about_once() {
    let warned = WarnedRows::default();
    assert!(warn_once_about_row(&warned, 7, "x", None));
    assert!(!warn_once_about_row(&warned, 7, "x", None));
    assert!(warn_once_about_row(&warned, 8, "x", None));
}

#[tokio::test]
async fn save_and_load_messages() {
    let store = Store::for_test().await;
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("failed to create session");

    store
        .save_event(
            session_id,
            &meka_base::conversation::Event::Append(meka_base::conversation::Message::user(
                "hello",
            )),
            None,
        )
        .await
        .expect("failed to save message");
    store
        .save_message(session_id, "assistant", "hi there")
        .await
        .expect("failed to save message");

    let messages = store
        .load_messages(session_id, RowRange::All)
        .await
        .expect("failed to load messages");

    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0].kind, "user_blocks");
    assert_eq!(messages[0].content, r#"[{"type":"text","text":"hello"}]"#);
    assert_eq!(messages[1].kind, "assistant");
    assert_eq!(messages[1].content, "hi there");
}

#[tokio::test]
async fn the_last_session_id_is_none_until_a_session_exists() {
    let store = Store::for_test().await;
    assert!(store.last_session_id(None).await.expect("failed").is_none());

    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("failed to create session");
    let last = store
        .last_session_id(None)
        .await
        .expect("failed to get last session");
    assert_eq!(last, Some(session_id));
}

#[tokio::test]
async fn find_sessions_by_prefix_empty_db() {
    let store = Store::for_test().await;
    let matches = store
        .find_sessions_by_prefix("abc")
        .await
        .expect("failed prefix lookup");
    assert!(matches.is_empty());
}

#[tokio::test]
async fn find_sessions_by_prefix_unique_match() {
    let store = Store::for_test().await;
    let id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("failed to create session");
    // First 8 hex chars (before the first dash), guaranteed unique for a freshly-generated
    // random UUID with only one row in the DB.
    let prefix: String = id.to_string().chars().take(8).collect();
    let matches = store
        .find_sessions_by_prefix(&prefix)
        .await
        .expect("failed prefix lookup");
    assert_eq!(matches, vec![id]);
}

#[tokio::test]
async fn find_sessions_by_prefix_no_match() {
    let store = Store::for_test().await;
    store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("failed to create session");
    let matches = store
        .find_sessions_by_prefix("ffffffff")
        .await
        .expect("failed prefix lookup");
    // Real UUIDs are random; collision with this prefix is astronomically unlikely but
    // theoretically possible; re-create a session if so.
    assert!(matches.is_empty() || matches.len() == 1);
}

#[tokio::test]
async fn find_sessions_by_prefix_rejects_non_hex_chars() {
    let store = Store::for_test().await;
    store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("failed to create session");
    // SQL `%` and `_` wildcards must not slip through as prefix chars.
    for bad in ["%", "_", "abc%", "ab_c", "g0g0", "x123"] {
        let matches = store
            .find_sessions_by_prefix(bad)
            .await
            .expect("failed prefix lookup");
        assert!(
            matches.is_empty(),
            "non-hex prefix {bad:?} should match nothing"
        );
    }
}

#[tokio::test]
async fn find_sessions_by_prefix_empty_prefix_matches_nothing() {
    let store = Store::for_test().await;
    store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("failed to create session");
    let matches = store
        .find_sessions_by_prefix("")
        .await
        .expect("failed prefix lookup");
    assert!(
        matches.is_empty(),
        "empty prefix must not match every session"
    );
}

#[tokio::test]
async fn delete_session_removes_lock_file() {
    let store = Store::for_test().await;
    let session = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create");
    let lock_path = store.lock_dir.join(format!("{session}.lock"));
    std::fs::write(&lock_path, "").expect("write lock");

    store.delete_session(session).await.expect("delete");
    assert!(
        !lock_path.exists(),
        "deleting a session must remove its lock file"
    );
}

/// A session another Meka process has open is not one this process may delete.
///
/// `meka session remove <id>` against a live screen exited 0 having said nothing at all: the
/// count goes through `tracing::info!`, invisible at the default level. The row and its
/// messages cascaded away underneath a conversation that carried on as though nothing had
/// happened, until its next turn ran against the provider and *then* failed on a foreign-key
/// violation -- tokens spent, answer lost, and every later turn in that screen failing the same
/// way with no recovery.
#[tokio::test]
async fn deleting_a_session_another_process_holds_is_refused() {
    let store = Store::for_test().await;
    let session = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create");
    let _held = store.lock_session(session).expect("hold the session");

    match store.delete_session_unless_attached(session).await {
        Err(MekaError::SessionLocked(id)) => assert_eq!(id, session),
        other => panic!("expected SessionLocked, got {:?}", other.map(|_| "Ok(_)")),
    }
    assert!(
        store.session_exists(session).await.expect("exists"),
        "the refusal must leave the conversation alone, not merely report one"
    );
}

/// `agent_delete`'s door. A sub-agent spawned with `background: true` holds its own lock for
/// as long as it runs, and so does a sub-agent of its own, whose row the cascade from deleting
/// the child would otherwise take from under it.
#[tokio::test]
async fn a_tree_delete_refuses_while_a_descendant_is_held() {
    let store = Store::for_test().await;
    let parent = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("parent");
    let child = store
        .create_child_session_for_test(
            parent,
            None,
            Vec::new(),
            None,
            "read".to_string(),
            "test-profile".to_string(),
        )
        .await
        .expect("child")
        .0;
    let grandchild = store
        .create_child_session_for_test(
            child,
            None,
            Vec::new(),
            None,
            "read".to_string(),
            "test-profile".to_string(),
        )
        .await
        .expect("grandchild")
        .0;

    let held = store.lock_session(grandchild).expect("hold the grandchild");
    match store.delete_session_unless_attached(child).await {
        Err(MekaError::SessionLocked(id)) => assert_eq!(id, grandchild),
        other => panic!("expected SessionLocked, got {:?}", other.map(|_| "Ok(_)")),
    }
    assert!(
        store.session_exists(grandchild).await.expect("exists"),
        "nothing is deleted ahead of the refusal"
    );

    drop(held);
    assert!(
        store
            .delete_session_unless_attached(child)
            .await
            .expect("delete once nothing under it is held")
    );
    assert!(
        !store.session_exists(grandchild).await.expect("exists"),
        "the cascade takes the descendant with the child"
    );
    assert!(
        store.session_exists(parent).await.expect("exists"),
        "and stops at the child"
    );
}

/// The sweep that runs on every start, against a session someone is sitting in.
///
/// Only turns bump `updated_at` -- resuming does not touch it -- so a screen left at its prompt
/// past the retention window looks expired while a human is looking at it. Any `meka` start
/// that goes through `async_main` runs this sweep, so an unrelated invocation in another
/// terminal announced `deleted 1 session(s)` and destroyed the live one.
#[tokio::test]
async fn the_retention_sweep_spares_a_session_that_is_open() {
    let store = Store::for_test().await;
    let open = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create");
    let stale = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create");
    let long_ago = (chrono::Utc::now() - chrono::Duration::days(90)).to_rfc3339();
    for session in [open, stale] {
        store
            .set_session_updated_at_for_test(session, &long_ago)
            .await
            .expect("backdate");
    }
    let _held = store.lock_session(open).expect("hold the session");

    let sweep = store
        .delete_expired_sessions(std::time::Duration::from_secs(30 * 86_400))
        .await
        .expect("retention sweep");

    assert_eq!(sweep.deleted, 1, "the session nobody has open still goes");
    assert_eq!(
        sweep.attached_elsewhere, 1,
        "and the sweep has to be able to say what it left, or a count of deletions reads as \
             'everything matched went'"
    );
    assert!(store.session_exists(open).await.expect("exists"));
    assert!(!store.session_exists(stale).await.expect("exists"));
}

/// A session's lock is taken *before* its row is written, not after.
///
/// The window between the two is what `meka session remove --all` fell into: it enumerates
/// `SELECT id FROM sessions` at delete time, so it saw a row committed microseconds earlier
/// whose creator had not yet reached `flock`, took the lock nobody held, and cascaded the
/// conversation away underneath the process creating it. A contention run measured **42 lost
/// turns in 11,948** with four creators against two sweep loops, each ending
/// `FOREIGN KEY constraint failed` with the user's prompt gone.
///
/// Observed by ordering rather than by racing, deliberately. The window is microseconds wide,
/// so a test that waits for the row and then sweeps passes just as happily with the fix
/// reverted -- the first version of this test did exactly that. Volume does find it, but at
/// roughly one event per six hundred turns, which is a coin flip rather than a guard. Breaking
/// the insert instead makes the ordering directly visible: if the lock comes first, the
/// attempt leaves a lock file behind even though no row was ever written, and if it comes
/// second there is nothing in the directory at all.
#[tokio::test]
async fn a_session_is_locked_before_its_row_is_written() {
    let store = Store::for_test().await;
    let locks_before = std::fs::read_dir(&store.lock_dir)
        .expect("read the lock dir")
        .count();
    // Renamed rather than dropped, so the failure is a plain "no such table" from the insert
    // rather than anything the foreign keys have an opinion about.
    store
        .connection
        .call(|connection| connection.execute_batch("ALTER TABLE sessions RENAME TO hidden;"))
        .await
        .expect("hide the table");

    let refused = store
        .create_session_locked(
            None,
            "read".to_string(),
            false,
            None,
            None,
            "test-profile".to_string(),
            String::new(),
            |_| {},
        )
        .await;

    assert!(
        refused.is_err(),
        "the premise: with no `sessions` table the row cannot be written"
    );
    assert_eq!(
        std::fs::read_dir(&store.lock_dir)
            .expect("read the lock dir")
            .count(),
        locks_before + 1,
        "a creation that never wrote a row must still have taken its lock first; nothing in \
             the lock directory means the row went first, and a row that lands before its lock is \
             one a sweep can take"
    );
}

/// A fork whose copy cannot be written leaves no claim behind, and still claimed first.
///
/// The copy's id is claimed before its row exists, for the reason
/// [`Store::create_session_locked`] does it: a row committed ahead of its lock is one a
/// concurrent `meka session remove --all` enumerates and sweeps, after which the fork locks
/// the vanished id and hands its caller a session whose next turn dies on a foreign key.
///
/// That ordering used to be read off the file the claim left behind when the insert failed,
/// the way [`a_session_is_locked_before_its_row_is_written`] still reads the create door's.
/// Here the file is the defect: a copy nothing wrote a row for left one per failed attempt,
/// and the sweep that collects them runs only at `open()` and after a delete. So the file has
/// to go, and the ordering is read off the source instead, as the re-attach guards read
/// theirs. The source's own file stays, as it does after a copy that succeeds: its row is
/// still there, and unlinking the file another process locks it by could leave two holders.
#[tokio::test]
async fn a_fork_whose_copy_fails_leaves_no_claim_behind_and_still_claimed_first() {
    let store = Store::for_test().await;
    let source = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create");
    // The source's own lock file, taken and released here so it is in place before the probe
    // and the comparison below measures the copy's claim alone.
    drop(store.lock_session(source).expect("probe the source once"));
    let lock_files = || -> std::collections::BTreeSet<std::ffi::OsString> {
        std::fs::read_dir(&store.lock_dir)
            .expect("read the lock dir")
            .map(|entry| entry.expect("a directory entry").file_name())
            .collect()
    };
    let before = lock_files();
    // Renamed rather than dropped, so the copy fails on a plain "no such table" rather than on
    // anything the foreign keys have an opinion about.
    store
        .connection
        .call(|connection| connection.execute_batch("ALTER TABLE sessions RENAME TO hidden;"))
        .await
        .expect("hide the table");

    let refused = store
        .fork_session_locked(source, ForkOverrides::default(), SourceLock::Probe, |_| {})
        .await;

    assert!(
        refused.is_err(),
        "the premise: with no `sessions` table the copy cannot be written"
    );
    assert_eq!(
        lock_files(),
        before,
        "a copy that was never written must leave nothing in the lock directory, and the \
             source's own file must stay where it was"
    );
    assert!(
        store.lock_session(source).is_ok(),
        "and the probe's hold on the source is released with the refusal"
    );

    // The ordering, asserted against the source. Normalized first: CI's Windows checkout is
    // CRLF, and the closing-brace delimiter below would otherwise never match.
    let body = include_str!("../sessions.rs")
        .replace("\r\n", "\n")
        .split("pub async fn fork_session_locked(")
        .nth(1)
        .expect("the door this test is about")
        .split("\n    }\n")
        .next()
        .expect("splitting always yields a first part")
        .to_string();
    let claim = body
        .find("claim_a_fresh_id(new_id)")
        .expect("the copy's id is claimed in the door");
    let copy = body
        .find("fork_session_into(new_id")
        .expect("and the copy is written in the door");
    assert!(
        claim < copy,
        "the claim must come before the copy's row is written; found claim@{claim} copy@{copy}"
    );
}

/// A source another process is writing is refused, and a source the caller holds is not.
///
/// `Agent::run_turn` persists the user message before the provider answers, so a copy taken
/// mid-turn ends on a message nothing answered. Every fork door reaches this one method, so the
/// probe lives here rather than at the doors that remembered it (`meka session fork`) and the
/// ones that did not (`POST /fork`, `session/fork`). A second descriptor stands in for the
/// other process: `flock` conflicts across descriptors whether or not they share a process.
#[tokio::test]
async fn a_fork_refuses_a_source_another_process_holds_and_trusts_a_caller_that_does() {
    let store = Store::for_test().await;
    let source = seeded_session(&store).await;
    let held = store.lock_session(source).expect("hold the source");

    let refused = store
        .fork_session_locked(source, ForkOverrides::default(), SourceLock::Probe, |_| {})
        .await
        .err()
        .map(|error| error.to_string());
    assert_eq!(
        refused,
        Some(MekaError::SessionLocked(source).to_string()),
        "a probe against a held source must refuse with the source's id"
    );
    let (listed, _cursor) = store
        .list_sessions(10, None, &SessionFilter::default())
        .await
        .expect("list");
    assert_eq!(listed.len(), 1, "and no copy was written");

    let (copied, copy_lock) = store
        .fork_session_locked(
            source,
            ForkOverrides::default(),
            SourceLock::HeldByCaller,
            |_| {},
        )
        .await
        .expect("a caller that holds the source forks it")
        .expect("the source exists");
    assert!(copy_lock.is_ok(), "the copy's own lock is still taken");
    assert_ne!(copied, source);
    drop(held);

    let (copied_again, _lock) = store
        .fork_session_locked(source, ForkOverrides::default(), SourceLock::Probe, |_| {})
        .await
        .expect("a released source forks")
        .expect("the source exists");
    assert_ne!(copied_again, copied);
}

/// A probe of an id that names nothing leaves no lock file behind, like the copy's claim.
#[tokio::test]
async fn a_fork_of_an_unknown_id_leaves_neither_claim_behind() {
    let store = Store::for_test().await;
    let locks_before = std::fs::read_dir(&store.lock_dir)
        .expect("read the lock dir")
        .count();
    assert!(
        store
            .fork_session_locked(
                Uuid::new_v4(),
                ForkOverrides::default(),
                SourceLock::Probe,
                |_| {}
            )
            .await
            .expect("fork")
            .is_none()
    );
    assert_eq!(
        std::fs::read_dir(&store.lock_dir)
            .expect("read the lock dir")
            .count(),
        locks_before,
        "an unknown id is client-reachable and must not leave a file per attempt"
    );
}

/// Opening a row takes its lock first and reads second, and says which of the two failed.
#[tokio::test]
async fn opening_a_session_row_locks_then_reads_and_names_what_it_could_not_do() {
    let store = Store::for_test().await;
    let id = store
        .create_session(
            Some(PathBuf::from("/work/main")),
            "test-profile".to_string(),
        )
        .await
        .expect("create");

    let (lock, summary) = store.open_session_row(id).await.expect("open");
    assert_eq!(summary.id, id);
    assert_eq!(summary.cwd, Some(PathBuf::from("/work/main")));
    assert!(
        matches!(store.lock_session(id), Err(MekaError::SessionLocked(_))),
        "the returned lock is the session's"
    );
    drop(lock);

    let held = store.lock_session(id).expect("hold it from elsewhere");
    assert!(
        matches!(
            store.open_session_row(id).await,
            Err(MekaError::SessionLocked(locked)) if locked == id
        ),
        "a held session is refused before it is read"
    );
    drop(held);

    let locks_before = std::fs::read_dir(&store.lock_dir)
        .expect("read the lock dir")
        .count();
    let missing = Uuid::new_v4();
    assert!(
        matches!(
            store.open_session_row(missing).await,
            Err(MekaError::SessionNotFound(gone)) if gone == missing
        ),
        "a row that is gone is its own answer"
    );
    assert_eq!(
        std::fs::read_dir(&store.lock_dir)
            .expect("read the lock dir")
            .count(),
        locks_before,
        "and the claim on an id nobody has leaves no file behind"
    );
}

/// An import claims each root of the tree before its row lands, the ordering every other door
/// that mints a session keeps, and releases it once written.
///
/// The lock file is the proof, as in `a_session_is_locked_before_its_row_is_written`: a claim
/// creates it, and nothing else in an import does. Only roots are claimed, because a
/// sub-agent's row is never opened on its own.
#[tokio::test]
async fn an_import_claims_its_roots_before_their_rows_and_lets_go_after() {
    let store = Store::for_test().await;
    let root = Uuid::new_v4();
    let child = Uuid::new_v4();
    let record = |id, parent| ImportSessionRecord {
        new_id: id,
        new_parent_id: parent,
        created_at: chrono::Utc::now().to_rfc3339(),
        cwd: None,
        permission: meka_base::permission::Permission::Read,
        approvals: false,
        capabilities_json: None,
        additional_roots: Vec::new(),
        subagent_spec_json: parent.map(|_| "{\"tools\":[]}".to_string()),
        profile: "work".to_string(),
        project: String::new(),
        title: None,
        pinned_at: None,
        stats: meka_base::stats::SessionStatsSnapshot::default(),
        turns: Vec::new(),
        events: Vec::new(),
        scratchpad_entries: Vec::new(),
    };
    store
        .import_sessions(
            vec![record(root, None), record(child, Some(root))],
            Vec::new(),
        )
        .await
        .expect("import");

    assert!(
        store.lock_dir.join(format!("{root}.lock")).exists(),
        "the root was claimed ahead of its row"
    );
    assert!(
        !store.lock_dir.join(format!("{child}.lock")).exists(),
        "a sub-agent's row is never opened on its own, so it is not claimed"
    );
    assert!(
        store.lock_session(root).is_ok(),
        "and the claim was released once the row existed"
    );
}

/// An archive refused while it is still being encoded leaves no claim behind.
///
/// The roots were claimed ahead of the encoding, whose every `?` returned past the arm that
/// let the claims go, so a refused archive left one file per root for a sweep that runs only
/// at `open()` and after a delete. A path that is not UTF-8 is what `serde` refuses to encode,
/// which an archive written by hand can carry; Unix only, because the other platforms cannot
/// spell one.
#[cfg(unix)]
#[tokio::test]
async fn an_import_refused_while_encoding_leaves_no_claim_behind() {
    use std::os::unix::ffi::OsStrExt;

    let store = Store::for_test().await;
    let root = Uuid::new_v4();
    let refused = store
        .import_sessions(
            vec![ImportSessionRecord {
                new_id: root,
                new_parent_id: None,
                created_at: chrono::Utc::now().to_rfc3339(),
                cwd: None,
                permission: meka_base::permission::Permission::Read,
                approvals: false,
                capabilities_json: None,
                additional_roots: vec![PathBuf::from(std::ffi::OsStr::from_bytes(
                    b"/not-\xffutf8",
                ))],
                subagent_spec_json: None,
                profile: "work".to_string(),
                project: String::new(),
                title: None,
                pinned_at: None,
                stats: meka_base::stats::SessionStatsSnapshot::default(),
                turns: Vec::new(),
                events: Vec::new(),
                scratchpad_entries: Vec::new(),
            }],
            Vec::new(),
        )
        .await;

    assert!(
        refused.is_err(),
        "the premise: a root list that cannot be encoded refuses the archive"
    );
    assert!(
        !store.lock_dir.join(format!("{root}.lock")).exists(),
        "a refused archive must not leave its root's claim behind"
    );
    assert!(
        !store.session_exists(root).await.expect("exists"),
        "and wrote nothing"
    );
}

/// The sweep decides on the rows as they are, not on a list read a moment earlier.
///
/// Selecting candidates and then deleting them by id is two statements where there was one, so
/// a condition checked only in the first can stop being true in between. The one that matters
/// is "no schedule ahead of it": `parent_session_id` cascades, so a schedule created against a
/// sub-agent child in that gap would be swept away with a parent nothing has locked, and the
/// lock cannot stand in for the check because it is the *parent* being deleted and the
/// *child* that acquired the schedule.
///
/// Driven through [`Store::delete_the_unattached_among`] directly, with a candidate
/// that already owns a schedule, because the gap itself is microseconds wide and not something
/// a test can sit inside. What it pins is the property that closes it: the predicate is in the
/// delete, not only in the select.
#[tokio::test]
async fn the_sweep_re_checks_its_own_condition_inside_the_delete() {
    let store = Store::for_test().await;
    let scheduled = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create");
    let ordinary = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create");
    store
        .schedule_store()
        .create_schedule(
            &meka_base::schedule::Schedule {
                attempts: 0,
                id: "schedule-1".to_string(),
                session_id: scheduled,
                timing: meka_base::schedule::Timing::parse_every("1h").expect("parses"),
                prompt: "check the thing".to_string(),
                gate: None,
                created_at: chrono::Utc::now(),
                last_fired_at: None,
                next_fire_at: chrono::Utc::now() + chrono::Duration::hours(1),
            },
            usize::MAX,
        )
        .await
        .expect("create the schedule");

    let sweep = store
        .delete_the_unattached_among(&[scheduled, ordinary], EXPIRABLE, None)
        .await
        .expect("sweep");

    assert_eq!(sweep.deleted, 1, "only the one with nothing ahead of it");
    assert!(
        store.session_exists(scheduled).await.expect("exists"),
        "a session a schedule still depends on must survive a delete it was listed for"
    );
    assert!(!store.session_exists(ordinary).await.expect("exists"));
}

/// The cutoff the candidates were selected under is re-applied inside the delete. A session
/// resumed and released between the select and the delete has a fresh `updated_at`, and the
/// stale list still names it; deleting on the list alone took the conversation with it.
#[tokio::test]
async fn a_session_touched_since_it_was_listed_survives_the_retention_delete() {
    let store = Store::for_test().await;
    let fresh = store
        .create_session_locked(
            None,
            "read".to_string(),
            false,
            None,
            None,
            "test-profile".to_string(),
            String::new(),
            |_| {},
        )
        .await
        .expect("create")
        .0;
    let cutoff = (chrono::Utc::now() - chrono::Duration::days(30)).to_rfc3339();
    let sweep = store
        .delete_the_unattached_among(&[fresh], "", Some(cutoff.as_str()))
        .await
        .expect("sweep");
    assert_eq!(sweep.deleted, 0);
    assert!(
        store.session_exists(fresh).await.expect("exists"),
        "a row newer than the cutoff is not the one the list meant"
    );
}

/// `meka session remove --all` is the same rule with no window: everything except what someone
/// else is using.
#[tokio::test]
async fn delete_all_spares_a_session_that_is_open() {
    let store = Store::for_test().await;
    let open = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create");
    let other = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create");
    let _held = store.lock_session(open).expect("hold the session");

    let sweep = store.delete_all_sessions().await.expect("delete all");

    assert_eq!(sweep.deleted, 1);
    assert_eq!(sweep.attached_elsewhere, 1);
    assert!(store.session_exists(open).await.expect("exists"));
    assert!(!store.session_exists(other).await.expect("exists"));
}

#[tokio::test]
async fn a_random_id_is_not_an_existing_session() {
    let store = Store::for_test().await;
    let fake_id = Uuid::new_v4();
    assert!(
        !store
            .session_exists(fake_id)
            .await
            .expect("failed to check")
    );
}

#[tokio::test]
async fn multiple_sessions() {
    let store = Store::for_test().await;
    let session1 = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("failed");
    let session2 = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("failed");

    store
        .save_event(
            session1,
            &meka_base::conversation::Event::Append(meka_base::conversation::Message::user("msg1")),
            None,
        )
        .await
        .expect("failed");
    store
        .save_event(
            session2,
            &meka_base::conversation::Event::Append(meka_base::conversation::Message::user("msg2")),
            None,
        )
        .await
        .expect("failed");

    let messages1 = store
        .load_messages(session1, RowRange::All)
        .await
        .expect("failed");
    let messages2 = store
        .load_messages(session2, RowRange::All)
        .await
        .expect("failed");

    assert_eq!(messages1.len(), 1);
    assert_eq!(messages1[0].content, r#"[{"type":"text","text":"msg1"}]"#);
    assert_eq!(messages2.len(), 1);
    assert_eq!(messages2[0].content, r#"[{"type":"text","text":"msg2"}]"#);
}

#[tokio::test]
async fn an_expired_session_is_deleted() {
    let store = Store::for_test().await;
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("failed");
    store
        .save_event(
            session_id,
            &meka_base::conversation::Event::Append(meka_base::conversation::Message::user(
                "hello",
            )),
            None,
        )
        .await
        .expect("failed");

    // Backdate the session to 100 days ago
    let old_date = (chrono::Utc::now() - chrono::TimeDelta::days(100)).to_rfc3339();
    store
        .connection
        .call(move |connection| -> rusqlite::Result<_> {
            connection.execute(
                "UPDATE sessions SET updated_at = ?1 WHERE id = ?2",
                rusqlite::params![old_date, session_id.to_string()],
            )?;
            Ok(())
        })
        .await
        .expect("failed to backdate");

    let deleted = store
        .delete_expired_sessions(std::time::Duration::from_secs(30 * 86_400))
        .await
        .expect("failed to delete");
    assert_eq!(deleted.deleted, 1);
    assert!(!store.session_exists(session_id).await.expect("failed"));

    let messages = store
        .load_messages(session_id, RowRange::All)
        .await
        .expect("failed");
    assert!(messages.is_empty());
}

/// The FK cascade must not take a schedule-owning child with its stale parent.
///
/// A session holding a schedule is not idle, whatever its `updated_at` says: only turns
/// bump that column, so a gated watcher that evaluates every tick and rarely fires looks
/// untouched precisely while it is doing its job.
///
/// Sparing only the row named by `schedules.session_id` left the guard half-built:
/// `parent_session_id` carries `ON DELETE CASCADE`, so a root session that has gone quiet
/// still deletes its sub-agent children, and a schedule created against a child -- which the
/// HTTP surface allows, gating only on the session existing -- went with them. The sweep then
/// reported one deletion and said nothing about the schedule it destroyed.
#[tokio::test]
async fn retention_spares_the_parent_of_a_child_that_has_a_schedule() {
    let store = Store::for_test().await;
    let parent = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create parent");
    let child = store
        .create_child_session_for_test(
            parent,
            None,
            Vec::new(),
            None,
            "read".to_string(),
            "test-profile".to_string(),
        )
        .await
        .expect("create child")
        .0;

    let schedule = meka_base::schedule::Schedule {
        attempts: 0,
        id: uuid::Uuid::new_v4().to_string(),
        session_id: child,
        timing: meka_base::schedule::Timing::parse_every("30m").expect("parses"),
        prompt: "check the build".to_string(),
        gate: None,
        created_at: chrono::Utc::now(),
        last_fired_at: None,
        next_fire_at: chrono::Utc::now() + chrono::Duration::minutes(30),
    };
    store
        .schedule_store()
        .create_schedule(&schedule, usize::MAX)
        .await
        .expect("save schedule");

    // Only the parent looks ancient; the child is what owns the future.
    let ancient = (chrono::Utc::now() - chrono::Duration::days(400)).to_rfc3339();
    store
        .set_session_updated_at_for_test(parent, &ancient)
        .await
        .expect("backdate");

    store
        .delete_expired_sessions(std::time::Duration::from_secs(30 * 86_400))
        .await
        .expect("sweep");

    assert!(
        store.session_exists(child).await.expect("exists"),
        "the child owning the schedule was cascaded away with its stale parent"
    );
    assert!(
        store.session_exists(parent).await.expect("exists"),
        "the parent must be spared too, since deleting it is what takes the child"
    );
}

/// Retention must leave a session alone while it still owns a schedule.
///
/// It did not: the cascade took the schedule along with the session, and the sweep reported
/// only "deleted N session(s)".
#[tokio::test]
async fn retention_spares_a_session_that_still_has_a_schedule() {
    let store = Store::for_test().await;
    let watcher = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create");
    let plain = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create");

    let schedule = meka_base::schedule::Schedule {
        attempts: 0,
        id: uuid::Uuid::new_v4().to_string(),
        session_id: watcher,
        timing: meka_base::schedule::Timing::parse_every("30m").expect("parses"),
        prompt: "check the build".to_string(),
        gate: None,
        created_at: chrono::Utc::now(),
        last_fired_at: None,
        next_fire_at: chrono::Utc::now() + chrono::Duration::minutes(30),
    };
    store
        .schedule_store()
        .create_schedule(&schedule, usize::MAX)
        .await
        .expect("save schedule");

    // Both look ancient by `updated_at`; only one of them has a future.
    let ancient = (chrono::Utc::now() - chrono::Duration::days(400)).to_rfc3339();
    for id in [watcher, plain] {
        store
            .set_session_updated_at_for_test(id, &ancient)
            .await
            .expect("backdate");
    }

    store
        .delete_expired_sessions(std::time::Duration::from_secs(30 * 86_400))
        .await
        .expect("sweep");

    assert!(
        store.session_exists(watcher).await.expect("exists"),
        "a session with a pending schedule must survive retention"
    );
    assert!(
        !store.session_exists(plain).await.expect("exists"),
        "a genuinely idle session should still be swept"
    );
    assert_eq!(
        store
            .schedule_store()
            .list_schedules(watcher)
            .await
            .expect("list")
            .len(),
        1,
        "the schedule must survive with its session"
    );
}

/// An inbox item still open keeps its session's tree from the retention sweep, whatever the
/// root's age: it was accepted, and its producer is owed its end. Once it is closed (withdrawn
/// here) the root expires as any other.
#[tokio::test]
async fn the_retention_sweep_spares_a_root_with_an_item_waiting_in_its_inbox() {
    let store = Store::for_test().await;
    let root = plain_session(&store, "an old root something was just left for").await;
    let old = (chrono::Utc::now() - chrono::TimeDelta::days(100)).to_rfc3339();
    store
        .set_session_updated_at_for_test(root, &old)
        .await
        .expect("backdate");
    let left = store
        .inbox_store()
        .enqueue(
            crate::inbox::NewInboxItem::from_parts(
                root,
                meka_base::conversation::InboxClass::Steer,
                Some("a producer".to_string()),
                "accepted, and waiting for its turn",
            )
            .expect("a non-blank body"),
        )
        .await
        .expect("enqueue");
    let retention = std::time::Duration::from_secs(30 * 86_400);

    let sweep = store
        .delete_expired_sessions(retention)
        .await
        .expect("sweep");
    assert_eq!(
        sweep.deleted, 0,
        "the root went with the item it had accepted"
    );
    assert!(store.session_exists(root).await.expect("exists"));
    assert!(
        store
            .inbox_store()
            .get(left.id)
            .await
            .expect("read the item")
            .is_some()
    );

    store
        .inbox_store()
        .withdraw(left.id, None, None)
        .await
        .expect("withdraw");
    let sweep = store
        .delete_expired_sessions(retention)
        .await
        .expect("sweep");
    assert_eq!(sweep.deleted, 1, "a closed item keeps nothing");
    assert!(!store.session_exists(root).await.expect("exists"));
}

/// An idle server's delete spares a root while an item waits in the inbox of a sub-agent under
/// it, since the cascade would take the item with the root.
#[tokio::test]
async fn an_idle_delete_spares_a_root_whose_sub_agent_has_an_item_waiting() {
    let store = Store::for_test().await;
    let root = plain_session(&store, "a root").await;
    let child = plain_session(&store, "its sub-agent").await;
    store.mark_spawned_for_test(child, root).await;
    store
        .inbox_store()
        .enqueue(
            crate::inbox::NewInboxItem::from_parts(
                child,
                meka_base::conversation::InboxClass::Followup,
                Some("your parent agent".to_string()),
                "waiting for the parent's next call",
            )
            .expect("a non-blank body"),
        )
        .await
        .expect("enqueue");

    assert!(
        !store
            .delete_session_if_expirable(root)
            .await
            .expect("delete")
    );
    assert!(store.session_exists(root).await.expect("exists"));
    assert!(store.session_exists(child).await.expect("exists"));
}

/// The retention sweep's line says its window in the largest unit that divides it.
#[test]
fn the_session_sweep_says_its_window_in_whole_units() {
    let sweep = SessionSweep {
        deleted: 2,
        attached_elsewhere: 0,
    };
    let line = sweep.describe(std::time::Duration::from_secs(90 * 86_400));
    assert!(line.contains("not updated in 90 days"), "{line}");
}

#[tokio::test]
async fn delete_expired_sessions_keeps_recent() {
    let store = Store::for_test().await;
    let old_session = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("failed");
    let new_session = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("failed");

    store
        .save_event(
            old_session,
            &meka_base::conversation::Event::Append(meka_base::conversation::Message::user("old")),
            None,
        )
        .await
        .expect("failed");
    store
        .save_event(
            new_session,
            &meka_base::conversation::Event::Append(meka_base::conversation::Message::user("new")),
            None,
        )
        .await
        .expect("failed");

    // Backdate only the old session
    let old_date = (chrono::Utc::now() - chrono::TimeDelta::days(100)).to_rfc3339();
    store
        .connection
        .call(move |connection| -> rusqlite::Result<_> {
            connection.execute(
                "UPDATE sessions SET updated_at = ?1 WHERE id = ?2",
                rusqlite::params![old_date, old_session.to_string()],
            )?;
            Ok(())
        })
        .await
        .expect("failed to backdate");

    let deleted = store
        .delete_expired_sessions(std::time::Duration::from_secs(30 * 86_400))
        .await
        .expect("failed to delete");
    assert_eq!(deleted.deleted, 1);
    assert!(!store.session_exists(old_session).await.expect("failed"));
    assert!(store.session_exists(new_session).await.expect("failed"));
}

/// `--older-than-days` puts a raw number in the user's hands, so a mistyped run of digits must
/// not panic. `TimeDelta` overflows near 10^11 days and `Utc::now() - delta` near 96.4 million,
/// so both bounds need covering; either way nothing is old enough to match.
#[tokio::test]
async fn delete_expired_sessions_survives_absurd_windows() {
    let store = Store::for_test().await;
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create");
    store
        .save_event(
            session_id,
            &meka_base::conversation::Event::Append(meka_base::conversation::Message::user(
                "hello",
            )),
            None,
        )
        .await
        .expect("save");

    for days in [96_500_000, u64::MAX] {
        let deleted = store
            .delete_expired_sessions(std::time::Duration::from_secs(days.saturating_mul(86_400)))
            .await
            .expect("must not panic or error");
        assert_eq!(deleted.deleted, 0, "{days} days should match nothing");
    }
    assert!(store.session_exists(session_id).await.expect("exists"));
}

#[tokio::test]
async fn clearing_a_session_removes_its_messages() {
    let store = Store::for_test().await;
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("failed");

    store
        .save_event(
            session_id,
            &meka_base::conversation::Event::Append(meka_base::conversation::Message::user(
                "hello",
            )),
            None,
        )
        .await
        .expect("failed");
    store
        .save_message(session_id, "assistant", "hi")
        .await
        .expect("failed");

    let messages = store
        .load_messages(session_id, RowRange::All)
        .await
        .expect("failed");
    assert_eq!(messages.len(), 2);

    store
        .clear_messages(session_id)
        .await
        .expect("failed to clear");

    let messages = store
        .load_messages(session_id, RowRange::All)
        .await
        .expect("failed");
    assert!(messages.is_empty());

    // Session itself should still exist
    assert!(store.session_exists(session_id).await.expect("failed"));
}

/// A surface with the room names how much of a title it can hold, and the listing cuts to
/// that; the plain listing cuts to what every wire carries.
#[tokio::test]
async fn a_listing_sized_for_a_surface_keeps_the_title_to_its_room() {
    let store = Store::for_test().await;
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create_session");
    let cap = meka_base::conversation::TITLE_CHARS;
    store
        .save_event(
            session_id,
            &meka_base::conversation::Event::Append(meka_base::conversation::Message::user(
                "a".repeat(cap + 150),
            )),
            None,
        )
        .await
        .expect("save_message");
    let (wire, _) = store
        .list_sessions(10, None, &SessionFilter::default())
        .await
        .expect("list_sessions");
    assert_eq!(wire[0].title.chars().count(), cap);
    let (sized, _) = store
        .list_sessions_titled_within(10, None, &SessionFilter::default(), cap + 100)
        .await
        .expect("list_sessions_titled_within");
    assert_eq!(sized[0].title.chars().count(), cap + 100);
}

/// A copy a fork or an import has not finished is listed by nothing: not the listing, the
/// search, the last session `-c` resumes, nor a prefix. The startup sweep takes one a crash
/// left behind, and spares one another process holds, which may be writing it still.
#[tokio::test]
async fn an_unfinished_copy_is_listed_by_nothing_and_swept_once_unheld() {
    use meka_base::conversation::{Event, Message};
    let store = Store::for_test().await;
    let whole = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create_session");
    let unfinished = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create_session");
    for session in [whole, unfinished] {
        store
            .save_event(session, &Event::Append(Message::user("about herons")), None)
            .await
            .expect("save");
    }
    store
        .run_sql_for_test(&format!(
            "UPDATE sessions SET incomplete = 1, title = 'herons' WHERE id = '{unfinished}'"
        ))
        .await;

    let (listed, _) = store
        .list_sessions(10, None, &SessionFilter::default())
        .await
        .expect("list");
    assert_eq!(
        listed.iter().map(|session| session.id).collect::<Vec<_>>(),
        [whole]
    );
    assert_eq!(
        store.last_session_id(None).await.expect("last"),
        Some(whole)
    );
    assert!(
        store
            .find_sessions_by_prefix(&unfinished.to_string()[..8])
            .await
            .expect("prefix")
            .is_empty()
    );
    let found = store
        .search_sessions(
            "herons",
            10,
            SessionReach::Store(crate::SessionFilter {
                include_children: false,
                ..Default::default()
            }),
        )
        .await
        .expect("search");
    assert_eq!(
        found.iter().map(|hit| hit.session.id).collect::<Vec<_>>(),
        [whole]
    );

    // A fork of a sub-agent keeps its parent, which is whole: the tree it hangs in leaves it
    // out, and the sweep takes it as it takes an unfinished root.
    let child = Uuid::new_v4();
    store
        .run_sql_for_test(&format!(
            "INSERT INTO sessions (id, created_at, updated_at, parent_session_id, incomplete) \
                 VALUES ('{child}', 'now', 'now', '{whole}', 1)"
        ))
        .await;
    assert_eq!(
        store
            .load_session_tree(whole)
            .await
            .expect("tree")
            .iter()
            .map(|row| row.id)
            .collect::<Vec<_>>(),
        [whole]
    );

    let held = store.lock_session(unfinished).expect("lock");
    let spared = store.delete_unfinished_copies().await.expect("sweep");
    assert_eq!((spared.deleted, spared.attached_elsewhere), (1, 1));
    assert!(!store.session_exists(child).await.expect("exists"));
    drop(held);
    let swept = store.delete_unfinished_copies().await.expect("sweep");
    assert_eq!(swept.deleted, 1);
    assert!(!store.session_exists(unfinished).await.expect("exists"));
    assert!(store.session_exists(whole).await.expect("exists"));
}

/// A copy whose future is dropped partway, as a request whose client went away drops it, is
/// taken back rather than left for the next startup.
#[tokio::test]
async fn a_copy_dropped_partway_is_taken_back() {
    let store = Store::for_test().await;
    let copy = Uuid::new_v4();
    store
        .run_sql_for_test(&format!(
            "INSERT INTO sessions (id, created_at, updated_at, incomplete) \
                 VALUES ('{copy}', 'now', 'now', 1)"
        ))
        .await;
    drop(UnfinishedCopies::new(store.clone(), vec![copy]));
    for _ in 0..100 {
        if !store.session_exists(copy).await.expect("exists") {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("the dropped copy is still there");
}

/// The turn sweep judges no session a copy is still being written into: its latest boundary
/// may not have arrived.
#[tokio::test]
async fn the_turn_sweep_passes_over_an_unfinished_copy() {
    let store = Store::for_test().await;
    let session = bare_session(&store).await;
    let (_, old_rows) = closed_turn(&store, session, "old", days_ago(100)).await;
    boundary(&store, session).await;
    store
        .run_sql_for_test(&format!(
            "UPDATE sessions SET incomplete = 1 WHERE id = '{session}'"
        ))
        .await;
    let sweep = store
        .delete_expired_turns(thirty_days_ago(), None)
        .await
        .expect("sweep");
    assert_eq!(sweep, TurnSweep::default());
    let remaining = row_ids(&store, session).await;
    assert!(old_rows.iter().all(|id| remaining.contains(id)));
}

/// A fork commits as it goes, so another process's write waits for a chunk rather than for the
/// whole copy: a second connection reading while the copy runs sees the copy's row, marked
/// unfinished, before it is whole.
#[tokio::test]
async fn a_fork_commits_as_it_goes() {
    use meka_base::conversation::{Event, Message};
    let directory = tempfile::tempdir().expect("tempdir");
    let path = directory.path().join("meka.db");
    let store = Store::open(
        &path,
        &Default::default(),
        meka_base::clock::Clock::system(),
    )
    .await
    .expect("open");
    let source = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create_session");
    let rows = COPY_ROWS_PER_TRANSACTION * 3 + 1;
    store
        .save_events_atomic_marking_inbox(
            source,
            (0..rows)
                .map(|row| Event::Append(Message::user(format!("row {row}"))))
                .collect(),
            &[],
            None,
        )
        .await
        .expect("save");

    let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let watcher = std::thread::spawn({
        let done = Arc::clone(&done);
        let path = path.clone();
        move || {
            let connection = rusqlite::Connection::open(&path).expect("a second connection");
            connection
                .busy_timeout(std::time::Duration::from_secs(5))
                .expect("busy timeout");
            while !done.load(std::sync::atomic::Ordering::SeqCst) {
                let unfinished: i64 = connection
                    .query_row(
                        "SELECT COUNT(*) FROM sessions WHERE incomplete <> 0",
                        [],
                        |row| row.get(0),
                    )
                    .expect("read");
                if unfinished > 0 {
                    return true;
                }
            }
            false
        }
    });
    let forked = store
        .fork_session_for_test(source, ForkOverrides::default())
        .await
        .expect("fork")
        .expect("the source exists");
    done.store(true, std::sync::atomic::Ordering::SeqCst);
    assert!(
        watcher.join().expect("the watcher"),
        "the copy's row was committed ahead of its messages"
    );
    assert_eq!(
        store.load_history(forked).await.expect("history").len(),
        rows,
        "and every row arrived"
    );
    let (listed, _) = store
        .list_sessions(10, None, &SessionFilter::default())
        .await
        .expect("list");
    assert!(listed.iter().any(|session| session.id == forked), "whole");
}

/// A compaction's copies of the turns it kept are the model's after its boundary and nobody
/// else's: the view reads them, while the log's pages, its history and the search index say
/// each kept turn once, where it was first said. A later message repeating a kept one is said,
/// and a fork and an archive carry the mark.
#[tokio::test]
async fn a_compaction_s_copies_are_the_model_s_alone() {
    use meka_base::conversation::{CompactionRecord, Event, Message};
    let store = Store::for_test().await;
    let session = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create_session");
    let said = [
        Message::user("first"),
        Message::assistant_text("one"),
        Message::user("second"),
        Message::assistant_text("pelicans"),
    ];
    store
        .save_events_atomic_marking_inbox(
            session,
            said.iter().cloned().map(Event::Append).collect(),
            &[],
            None,
        )
        .await
        .expect("save");
    let boundary = Event::CompactBoundary {
        summary: Message::user("the summary"),
        replaced_count: 4,
        record: CompactionRecord::for_test(),
        loaded_tools_snapshot: Default::default(),
        checklist_snapshot: Default::default(),
    };
    store
        .save_compaction(session, &boundary, &said[2..], None)
        .await
        .expect("compaction");
    store
        .save_event(session, &Event::Append(Message::user("second")), None)
        .await
        .expect("save");

    let texts = |events: Vec<Event>| -> Vec<String> {
        events
            .iter()
            .map(|event| match event {
                Event::Append(message) => message.text_content(),
                _ => "boundary".to_string(),
            })
            .collect()
    };
    assert_eq!(
        texts(store.load_view_events(session).await.expect("view")),
        ["boundary", "second", "pelicans", "second"]
    );
    let history = ["first", "one", "second", "pelicans", "boundary", "second"];
    assert_eq!(
        texts(
            store
                .load_history(session)
                .await
                .expect("history")
                .into_iter()
                .map(|recorded| recorded.event)
                .collect()
        ),
        history
    );
    let page = store
        .log_page_before(session, None, 100)
        .await
        .expect("page");
    assert_eq!(
        texts(page.into_iter().map(|row| row.event).collect()),
        history
    );
    let indexed: i64 = store
        .connection
        .call(|connection| {
            connection.query_row(
                "SELECT COUNT(*) FROM messages_fts WHERE messages_fts MATCH 'pelicans'",
                [],
                |row| row.get(0),
            )
        })
        .await
        .expect("count");
    assert_eq!(indexed, 1, "the index holds the turn once");

    let forked = store
        .fork_session_for_test(session, ForkOverrides::default())
        .await
        .expect("fork")
        .expect("the source exists");
    assert_eq!(
        texts(
            store
                .load_history(forked)
                .await
                .expect("history")
                .into_iter()
                .map(|recorded| recorded.event)
                .collect()
        ),
        history
    );
    let archive = crate::export::build_session_export(&store, session)
        .await
        .expect("export");
    let links: Vec<Option<usize>> = archive.sessions[0]
        .events
        .iter()
        .map(|event| event.copy_of)
        .collect();
    assert_eq!(links, [
        None,
        None,
        None,
        None,
        None,
        Some(2),
        Some(3),
        None
    ]);
    let plan = crate::export::plan_import(archive, crate::export::ImportInstallation {
        selected: None,
        default: None,
        configured: None,
        projects: Vec::new(),
        ..crate::export::ImportInstallation::for_test()
    })
    .expect("plans");
    let imported = plan.root_new_id;
    store
        .import_sessions(plan.records, plan.blobs)
        .await
        .expect("import");
    assert_eq!(
        texts(
            store
                .load_history(imported)
                .await
                .expect("history")
                .into_iter()
                .map(|recorded| recorded.event)
                .collect()
        ),
        history
    );
}

/// A copy a compaction kept says which turn said it and when, whoever wrote the copy, and a
/// fork and an archive carry that, under the turn ids each gives its turns.
#[tokio::test]
async fn a_copy_says_where_it_was_said_through_a_fork_and_an_archive() {
    use meka_base::conversation::{Event, Message};
    let store = Store::for_test().await;
    let id = plain_session(&store, "seed").await;
    let said = Uuid::new_v4();
    store
        .turn_store()
        .open_turn(
            id,
            said,
            meka_base::turn::TurnSource::Client,
            meka_base::permission::Permission::Read,
            "2026-10-06T10:00:00+00:00",
        )
        .await
        .expect("open");
    let kept = [Message::user("kept?"), Message::assistant_text("Kept.")];
    for message in &kept {
        store
            .save_event(id, &Event::Append(message.clone()), Some(said))
            .await
            .expect("save");
    }
    let boundary = Event::CompactBoundary {
        summary: Message::user("summary"),
        replaced_count: 3,
        record: meka_base::conversation::CompactionRecord::for_test(),
        loaded_tools_snapshot: Default::default(),
        checklist_snapshot: Default::default(),
    };
    store
        .save_compaction(id, &boundary, &kept, None)
        .await
        .expect("compaction");
    // Each copy against the row it stands for: the turn that said it and when.
    let copies_say = |session: Uuid| {
        let store = store.clone();
        async move {
            let rows = store
                .load_events_with_timestamps(session)
                .await
                .expect("load");
            let at: std::collections::HashMap<i64, EventStamp> = rows
                .iter()
                .map(|(stamp, _)| (stamp.id, stamp.clone()))
                .collect();
            rows.iter()
                .filter_map(|(stamp, _)| {
                    let original = at.get(&stamp.copy_of?)?;
                    Some((
                        stamp.said.clone(),
                        Some(SaidStamp {
                            turn_id: original.turn_id,
                            created_at: original.created_at.clone(),
                        }),
                    ))
                })
                .collect::<Vec<_>>()
        }
    };
    let pairs = copies_say(id).await;
    assert_eq!(pairs.len(), 2, "two copies");
    assert!(
        pairs.iter().all(|(says, stands_for)| says == stands_for),
        "{pairs:?}"
    );

    let (forked, _lock) = store
        .fork_session_locked(id, ForkOverrides::default(), SourceLock::Probe, |_| {})
        .await
        .expect("fork")
        .expect("the source exists");
    let pairs = copies_say(forked).await;
    assert_eq!(pairs.len(), 2, "the fork's copies");
    assert!(
        pairs.iter().all(|(says, stands_for)| says == stands_for),
        "{pairs:?}"
    );
    assert!(
        pairs.iter().all(|(says, _)| says
            .as_ref()
            .is_some_and(|said_in| said_in.turn_id != Some(said))),
        "under the fork's own turn id"
    );

    let archive = crate::export::build_session_export(&store, id)
        .await
        .expect("export");
    let carried: Vec<(Option<String>, Option<String>)> = archive.sessions[0]
        .events
        .iter()
        .filter(|event| event.copy_of.is_some())
        .map(|event| (event.said_turn_id.clone(), event.said_at.clone()))
        .collect();
    assert_eq!(carried.len(), 2);
    assert!(
        carried
            .iter()
            .all(|(turn, at)| turn.as_deref() == Some(said.to_string().as_str()) && at.is_some()),
        "{carried:?}"
    );
    let plan = crate::export::plan_import(archive, crate::export::ImportInstallation {
        selected: None,
        default: None,
        configured: None,
        projects: Vec::new(),
        ..crate::export::ImportInstallation::for_test()
    })
    .expect("plans");
    let imported = plan.root_new_id;
    store
        .import_sessions(plan.records, plan.blobs)
        .await
        .expect("import");
    let pairs = copies_say(imported).await;
    assert_eq!(pairs.len(), 2, "the import's copies");
    assert!(
        pairs.iter().all(|(says, stands_for)| says == stands_for),
        "{pairs:?}"
    );
}

/// A kept message the view rewrote on its way to the model, its thinking taken out or a retry
/// degrading it in place, is still the message its row holds: the copy stands for that row and
/// says the turn that said it, so history shows it once.
#[tokio::test]
async fn a_kept_message_the_view_rewrote_stands_for_the_row_it_was_said_in() {
    use meka_base::conversation::{ContentBlock, Event, Message, Role};
    let store = Store::for_test().await;
    let id = plain_session(&store, "seed").await;
    let (said, compacting) = (Uuid::new_v4(), Uuid::new_v4());
    for turn in [said, compacting] {
        store
            .turn_store()
            .open_turn(
                id,
                turn,
                meka_base::turn::TurnSource::Client,
                meka_base::permission::Permission::Read,
                "2026-10-06T10:00:00+00:00",
            )
            .await
            .expect("open");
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
    for event in [
        Event::Append(Message::user("look?")),
        Event::Append(answer),
        // Claude rejected a signature: the view takes the thinking out of every message.
        Event::Unsign,
    ] {
        store
            .save_event(id, &event, Some(said))
            .await
            .expect("save");
    }
    for event in [
        Event::Append(Message::user("next?")),
        // The next turn's retry rewrote its prompt in place.
        Event::Repair {
            replaced_count: 1,
            messages: vec![Message::user("next, degraded")],
        },
    ] {
        store
            .save_event(id, &event, Some(compacting))
            .await
            .expect("save");
    }
    let kept = [
        Message::user("look?"),
        Message::assistant_text("Seen."),
        Message::user("next, degraded"),
    ];
    let boundary = Event::CompactBoundary {
        summary: Message::user("summary"),
        replaced_count: 3,
        record: meka_base::conversation::CompactionRecord::for_test(),
        loaded_tools_snapshot: Default::default(),
        checklist_snapshot: Default::default(),
    };
    store
        .save_compaction(id, &boundary, &kept, Some(compacting))
        .await
        .expect("compaction");
    let rows = store.load_events_with_timestamps(id).await.expect("load");
    let appended: Vec<i64> = rows
        .iter()
        .filter(|(stamp, event)| {
            stamp.turn_id.is_some() && stamp.copy_of.is_none() && matches!(event, Event::Append(_))
        })
        .map(|(stamp, _)| stamp.id)
        .collect();
    let after: Vec<&(EventStamp, Event)> = rows
        .iter()
        .skip_while(|(_, event)| !matches!(event, Event::CompactBoundary { .. }))
        .skip(1)
        .collect();
    let copies: Vec<(Option<i64>, Option<Uuid>)> = after
        .iter()
        .filter(|(_, event)| matches!(event, Event::Append(_)))
        .map(|(stamp, _)| {
            (
                stamp.copy_of,
                stamp.said.as_ref().and_then(|said_in| said_in.turn_id),
            )
        })
        .collect();
    assert_eq!(
        copies,
        [
            (appended.first().copied(), Some(said)),
            (appended.get(1).copied(), Some(said)),
            (appended.get(2).copied(), Some(compacting)),
        ],
        "each copy stands for the row it was said in"
    );
    // Each copy holds what its row holds, and a repair after them restates the view the
    // model reads, which the rewrites had made of them.
    let held: Vec<&Message> = after
        .iter()
        .filter_map(|(_, event)| match event {
            Event::Append(message) => Some(message),
            _ => None,
        })
        .collect();
    assert!(
        matches!(held[1].content[0], ContentBlock::RedactedThinking { .. }),
        "{held:?}"
    );
    assert_eq!(held[2].text_content(), "next?");
    assert!(
        matches!(
            after.last(),
            Some((_, Event::Repair {
                replaced_count: 3,
                ..
            }))
        ),
        "{after:?}"
    );
    let view = store.load_view_events(id).await.expect("view");
    let view = meka_base::conversation::Conversation::from_events(view);
    let tail: Vec<&Message> = view.as_slice().iter().skip(1).collect();
    assert_eq!(
        tail,
        kept.iter().collect::<Vec<_>>(),
        "the view is as it was"
    );
    let history: Vec<String> = store
        .load_history(id)
        .await
        .expect("history")
        .iter()
        .filter_map(|recorded| match &recorded.event {
            Event::Append(message) => Some(message.text_content()),
            _ => None,
        })
        .collect();
    assert_eq!(
        history,
        ["seed", "look?", "Seen.", "next?"],
        "each said once"
    );

    // An archive carries the links, which an import takes as a compaction wrote them.
    let archive = crate::export::build_session_export(&store, id)
        .await
        .expect("export");
    let plan = crate::export::plan_import(archive, crate::export::ImportInstallation {
        selected: None,
        default: None,
        configured: None,
        projects: Vec::new(),
        ..crate::export::ImportInstallation::for_test()
    })
    .expect("plans");
    let imported = plan.root_new_id;
    store
        .import_sessions(plan.records, plan.blobs)
        .await
        .expect("import");
    let imported_history: Vec<String> = store
        .load_history(imported)
        .await
        .expect("history")
        .iter()
        .filter_map(|recorded| match &recorded.event {
            Event::Append(message) => Some(message.text_content()),
            _ => None,
        })
        .collect();
    assert_eq!(imported_history, history);
}

/// A kept message no row holds of its own, though an older row holds the same words, links
/// to nothing and leaves the copies before it on their own rows: history says the repeated
/// words twice, as they were said, and every other kept turn once.
#[tokio::test]
async fn a_kept_message_matching_an_older_row_leaves_the_others_on_their_rows() {
    use meka_base::conversation::{CompactionRecord, Event, Message};
    let store = Store::for_test().await;
    let session = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create_session");
    let said = [
        Message::user("yes"),
        Message::assistant_text("noted"),
        Message::user("go on"),
    ];
    store
        .save_events_atomic_marking_inbox(
            session,
            said.iter().cloned().map(Event::Append).collect(),
            &[],
            None,
        )
        .await
        .expect("save");
    let boundary = Event::CompactBoundary {
        summary: Message::user("the summary"),
        replaced_count: 3,
        record: CompactionRecord::for_test(),
        loaded_tools_snapshot: Default::default(),
        checklist_snapshot: Default::default(),
    };
    store
        .save_compaction(
            session,
            &boundary,
            &[
                Message::assistant_text("noted"),
                Message::user("go on"),
                Message::user("yes"),
            ],
            None,
        )
        .await
        .expect("compaction");
    let history: Vec<String> = store
        .load_history(session)
        .await
        .expect("history")
        .iter()
        .filter_map(|recorded| match &recorded.event {
            Event::Append(message) => Some(message.text_content()),
            _ => None,
        })
        .collect();
    assert_eq!(history, ["yes", "noted", "go on", "yes"]);
}

/// A kept message no row holds, a prompt whose own save failed before the compaction counted
/// as it, is a row of its own: history says it, where otherwise nothing would.
#[tokio::test]
async fn a_kept_message_no_row_holds_is_said_in_history() {
    use meka_base::conversation::{CompactionRecord, Event, Message};
    let store = Store::for_test().await;
    let session = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create_session");
    store
        .save_event(session, &Event::Append(Message::user("saved")), None)
        .await
        .expect("save");
    let boundary = Event::CompactBoundary {
        summary: Message::user("the summary"),
        replaced_count: 1,
        record: CompactionRecord::for_test(),
        loaded_tools_snapshot: Default::default(),
        checklist_snapshot: Default::default(),
    };
    store
        .save_compaction(
            session,
            &boundary,
            &[Message::user("saved"), Message::user("never saved")],
            None,
        )
        .await
        .expect("compaction");
    let history: Vec<String> = store
        .load_history(session)
        .await
        .expect("history")
        .iter()
        .filter_map(|recorded| match &recorded.event {
            Event::Append(message) => Some(message.text_content()),
            _ => None,
        })
        .collect();
    assert_eq!(history, ["saved", "never saved"]);
}

/// A session that opened on a bare invocation is listed by what it invoked, the row the
/// conversation reads its title from; the body the invocation expanded to names nothing.
#[tokio::test]
async fn list_sessions_title_reads_a_bare_invocation() {
    use meka_base::conversation::{ContentBlock, Event, InvocationKind, Message, Role};
    let store = Store::for_test().await;
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create_session");
    let opening = Message {
        role: Role::User,
        content: vec![
            ContentBlock::TurnContext {
                text: "<context/>".to_string(),
            },
            ContentBlock::Invocation {
                kind: InvocationKind::Skill,
                name: "review".to_string(),
                directive: String::new(),
                text: "Base directory for this skill: /skills/review".to_string(),
            },
        ],
        provider_fields: None,
    };
    store
        .save_event(session_id, &Event::Append(opening), None)
        .await
        .expect("save");
    store
        .save_event(
            session_id,
            &Event::Append(Message::user("later words")),
            None,
        )
        .await
        .expect("save");

    let (summaries, _next_cursor) = store
        .list_sessions(10, None, &SessionFilter::default())
        .await
        .expect("list_sessions");
    let summary = summaries.iter().find(|s| s.id == session_id).unwrap();
    assert_eq!(summary.title, "review");
}

/// An archive naming an image blob it does not carry and the store does not hold is refused in
/// the caller's words, before any row of it is written.
#[tokio::test]
async fn an_archive_referencing_a_blob_nobody_holds_is_refused_before_any_write() {
    let store = Store::for_test().await;
    let new_id = uuid::Uuid::new_v4();
    let hash = "0".repeat(64);
    let record = ImportSessionRecord {
        new_id,
        new_parent_id: None,
        created_at: "2026-08-31T00:00:00Z".to_string(),
        cwd: None,
        permission: meka_base::permission::Permission::Read,
        approvals: false,
        capabilities_json: None,
        additional_roots: Vec::new(),
        subagent_spec_json: None,
        profile: "test-profile".to_string(),
        project: String::new(),
        title: None,
        pinned_at: None,
        stats: Default::default(),
        turns: Vec::new(),
        events: vec![ImportedEvent {
            at: "2026-08-31T00:00:00Z".to_string(),
            event: meka_base::conversation::Event::Append(
                meka_base::conversation::Message::user_with_images("look", vec![
                    meka_base::image::ImageSource::Blob {
                        hash: hash.clone(),
                        media_type: "image/png".to_string(),
                        size: 3,
                    },
                ]),
            ),
            turn_id: None,
            copy_of: None,
            said: None,
            reply: None,
        }],
        scratchpad_entries: Vec::new(),
    };
    let error = store
        .import_sessions(vec![record], Vec::new())
        .await
        .expect_err("a reference nobody can resolve is refused");
    assert!(
        matches!(&error, MekaError::Usage(message) if message.contains(&hash)),
        "the refusal is the caller's to act on and names the blob: {error}"
    );
    assert!(
        store
            .session_info(new_id)
            .await
            .expect("session_info")
            .is_none(),
        "nothing was written"
    );
}

#[tokio::test]
async fn list_sessions_title_empty_session_has_empty_title() {
    // A session with zero user messages (e.g. created but Ctrl-C'd before first dispatch) falls
    // back to an empty title; it should not panic or render `<no user msg>` scaffolding.
    let store = Store::for_test().await;
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create_session");

    let (summaries, _next_cursor) = store
        .list_sessions(10, None, &SessionFilter::default())
        .await
        .expect("list_sessions");
    let summary = summaries.iter().find(|s| s.id == session_id).unwrap();
    assert_eq!(summary.title, "");
}

#[tokio::test]
async fn list_sessions_title_compacted_session() {
    // After `/compact`, the agent clears messages and inserts a single new user message
    // starting with `[Conversation summary from session compaction]`. That has no `<context>`
    // wrapper; `list_sessions` should surface the summary's words, not an empty title.
    let store = Store::for_test().await;
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create_session");

    let summary_message = "[Conversation summary from session compaction]\n\nSummary text here\n\n\
             [Post-compaction context]\n\n…";
    store
        .save_event(
            session_id,
            &meka_base::conversation::Event::Append(meka_base::conversation::Message::user(
                summary_message,
            )),
            None,
        )
        .await
        .expect("save_message");

    let (summaries, _next_cursor) = store
        .list_sessions(10, None, &SessionFilter::default())
        .await
        .expect("list_sessions");
    let summary = summaries.iter().find(|s| s.id == session_id).unwrap();
    assert_eq!(
        summary.title,
        "[Conversation summary from session compaction] Summary text here [Post-compaction \
             context] …",
        "compacted session should surface the summary marker as its title"
    );
}

#[tokio::test]
async fn list_sessions_title_unwrapped_user_message() {
    // The context block is added by `Agent::run_turn`, not by storage. A message written by
    // any other path carries none (`import_sessions` replays whatever an archive held), and
    // then its text is the prompt, so the title equals it.
    let store = Store::for_test().await;
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create_session");
    store
        .save_event(
            session_id,
            &meka_base::conversation::Event::Append(meka_base::conversation::Message::user(
                "prompt without any wrapper",
            )),
            None,
        )
        .await
        .expect("save_message");

    let (summaries, _next_cursor) = store
        .list_sessions(10, None, &SessionFilter::default())
        .await
        .expect("list_sessions");
    let summary = summaries.iter().find(|s| s.id == session_id).unwrap();
    assert_eq!(summary.title, "prompt without any wrapper");
}

#[tokio::test]
async fn session_metadata_round_trips() {
    let store = Store::for_test().await;

    // The NULL shape the screen and ACP get from `create_session_locked`, which they call with
    // permission, capabilities and token id all `None`: unset, so the re-attach helper falls
    // back to the process default.
    let plain = store
        .create_session(
            Some(std::path::PathBuf::from("/tmp/plain")),
            "test-profile".to_string(),
        )
        .await
        .expect("create plain");
    let plain_info = store
        .session_info(plain)
        .await
        .expect("session_info")
        .expect("plain row");
    assert_eq!(
        plain_info.permission,
        Some(meka_base::permission::Permission::Read)
    );
    assert_eq!(plain_info.capabilities_json, None);

    // Metadata path: persisted permission + capabilities + token_id round-trip verbatim.
    let with_meta = store
        .create_session_with_metadata(
            Some(std::path::PathBuf::from("/tmp/meta")),
            "read".to_string(),
            false,
            Some(r#"{"supports_reasoning_stream":true}"#.to_string()),
            Some("token_fp_1234".to_string()),
            "test-profile".to_string(),
            String::new(),
        )
        .await
        .expect("create with metadata");
    let meta_info = store
        .session_info(with_meta)
        .await
        .expect("session_info")
        .expect("meta row");
    assert_eq!(
        meta_info.permission,
        Some(meka_base::permission::Permission::Read)
    );
    assert_eq!(
        meta_info.capabilities_json.as_deref(),
        Some(r#"{"supports_reasoning_stream":true}"#)
    );
    assert_eq!(
        token_of(&store, with_meta).await.as_deref(),
        Some("token_fp_1234"),
        "token_id round-trips through the DB"
    );

    // `update_session` flips the persisted value.
    store
        .update_session(with_meta, SessionPatch {
            permission: Some(meka_base::permission::Permission::Workspace),
            ..Default::default()
        })
        .await
        .expect("update permission");
    let after_flip = store
        .session_info(with_meta)
        .await
        .expect("session_info")
        .expect("post-flip row");
    assert_eq!(
        after_flip.permission,
        Some(meka_base::permission::Permission::Workspace)
    );
}

#[tokio::test]
async fn create_child_session_writes_parent_id() {
    let store = Store::for_test().await;
    let parent = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create parent");
    let child = store
        .create_child_session_for_test(
            parent,
            None,
            Vec::new(),
            None,
            "read".to_string(),
            "test-profile".to_string(),
        )
        .await
        .expect("create child")
        .0;

    // Cross-check the column via list_sessions(include_children=true).
    let (summaries, _next_cursor) = store
        .list_sessions(100, None, &SessionFilter {
            include_children: true,
            ..Default::default()
        })
        .await
        .expect("list_sessions");
    let ids: Vec<_> = summaries.iter().map(|s| s.id).collect();
    assert!(ids.contains(&parent), "parent missing from listing");
    assert!(ids.contains(&child), "child missing from listing");
}

#[tokio::test]
async fn list_sessions_default_hides_children() {
    let store = Store::for_test().await;
    let parent = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create parent");
    let _child = store
        .create_child_session_for_test(
            parent,
            None,
            Vec::new(),
            None,
            "read".to_string(),
            "test-profile".to_string(),
        )
        .await
        .expect("create child")
        .0;

    let (default_view, _) = store
        .list_sessions(10, None, &SessionFilter::default())
        .await
        .expect("list");
    let ids: Vec<_> = default_view.iter().map(|s| s.id).collect();
    assert_eq!(ids.len(), 1);
    assert!(ids.contains(&parent), "parent should still be visible");

    let (full_view, _) = store
        .list_sessions(10, None, &SessionFilter {
            include_children: true,
            ..Default::default()
        })
        .await
        .expect("list");
    assert_eq!(full_view.len(), 2);
}

#[tokio::test]
async fn create_session_round_trips_cwd_through_session_info() {
    let store = Store::for_test().await;
    let cwd = PathBuf::from("/home/agent/proj-a");
    let sid = store
        .create_session(Some(cwd.clone()), "test-profile".to_string())
        .await
        .expect("create");

    let info = store
        .session_info(sid)
        .await
        .expect("session_info")
        .expect("present");
    assert_eq!(info.cwd, Some(cwd));
}

#[tokio::test]
async fn session_info_returns_none_for_unknown_id() {
    let store = Store::for_test().await;
    let absent = store
        .session_info(Uuid::new_v4())
        .await
        .expect("session_info");
    assert!(absent.is_none());
}

#[tokio::test]
async fn list_sessions_filters_by_cwd() {
    let store = Store::for_test().await;
    let cwd_a = PathBuf::from("/home/agent/proj-a");
    let cwd_b = PathBuf::from("/home/agent/proj-b");
    let a = store
        .create_session(Some(cwd_a.clone()), "test-profile".to_string())
        .await
        .expect("create a");
    let _b = store
        .create_session(Some(cwd_b.clone()), "test-profile".to_string())
        .await
        .expect("create b");

    let (only_a, next) = store
        .list_sessions(10, None, &SessionFilter {
            cwd: Some(cwd_a.clone()),
            ..Default::default()
        })
        .await
        .expect("list filtered");
    assert_eq!(only_a.len(), 1);
    assert_eq!(only_a[0].id, a);
    assert!(
        next.is_none(),
        "single result must not advertise a next page"
    );

    let (all, _) = store
        .list_sessions(10, None, &SessionFilter::default())
        .await
        .expect("list unfiltered");
    assert_eq!(all.len(), 2, "unfiltered must include both sessions");
}

#[tokio::test]
async fn list_sessions_cwd_filter_excludes_null_cwd_rows() {
    // A session created by `create_session(None, "test-profile".to_string())` recorded no cwd,
    // so it can never match a cwd filter: NULL is not equal to a TEXT value in SQL.
    let store = Store::for_test().await;
    let cwd = PathBuf::from("/home/agent/proj");
    let with_cwd = store
        .create_session(Some(cwd.clone()), "test-profile".to_string())
        .await
        .expect("create with cwd");
    let _without_cwd = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create without cwd");

    let (filtered, _) = store
        .list_sessions(10, None, &SessionFilter {
            cwd: Some(cwd.clone()),
            ..Default::default()
        })
        .await
        .expect("list");
    assert_eq!(filtered.len(), 1);
    assert_eq!(filtered[0].id, with_cwd);
}

#[tokio::test]
async fn list_sessions_pagination_cursor_round_trips() {
    let store = Store::for_test().await;
    // Create five sessions; cap each page at 2. Walking forward must visit all five exactly
    // once with monotonically older updated_at.
    let mut ids = Vec::new();
    for _ in 0..5 {
        let id = store
            .create_session(None, "test-profile".to_string())
            .await
            .expect("create");
        // `created_at`/`updated_at` use chrono::Utc::now(); pause to ensure each row's
        // timestamp is strictly newer (RFC3339 millisecond resolution).
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        ids.push(id);
    }

    let mut walked = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let (page, next) = store
            .list_sessions(2, cursor.as_deref(), &SessionFilter::default())
            .await
            .expect("list");
        for summary in &page {
            walked.push(summary.id);
        }
        if next.is_none() {
            break;
        }
        cursor = next;
        assert!(walked.len() <= 5, "infinite pagination loop");
    }
    // The walk emits sessions newest-first; the creation order is oldest-first, so reverse to
    // compare.
    ids.reverse();
    assert_eq!(walked, ids, "pagination must visit every row in order");
}

#[tokio::test]
async fn list_sessions_invalid_cursor_returns_error() {
    let store = Store::for_test().await;
    let result = store
        .list_sessions(10, Some("not_base64_at_all!!"), &SessionFilter::default())
        .await;
    assert!(
        result.is_err(),
        "garbage cursor must be rejected rather than silently ignored"
    );
}

#[tokio::test]
async fn delete_session_cascades_to_children() {
    let store = Store::for_test().await;
    let parent = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create parent");
    let child = store
        .create_child_session_for_test(
            parent,
            None,
            Vec::new(),
            None,
            "read".to_string(),
            "test-profile".to_string(),
        )
        .await
        .expect("create child")
        .0;

    // Populate the child with a message and a tool_output so the cascade has something to clean
    // up. This proves the descendant deletions run, not just the parent row.
    store
        .save_event(
            child,
            &meka_base::conversation::Event::Append(meka_base::conversation::Message::user(
                "hello from sub-agent",
            )),
            None,
        )
        .await
        .expect("save_message");
    store
        .save_scratchpad_entry(child, "fixture", "tool body")
        .await
        .expect("save_scratchpad_entry");

    let deleted = store.delete_session(parent).await.expect("delete parent");
    assert!(deleted);
    assert!(
        !store.session_exists(parent).await.expect("exists check"),
        "parent should be gone"
    );
    assert!(
        !store.session_exists(child).await.expect("exists check"),
        "child should be cascaded"
    );
    assert!(
        store
            .load_scratchpad_entry(child, "fixture")
            .await
            .expect("load")
            .is_none(),
        "child's tool_output should be gone"
    );
}

/// A sub-agent of `parent`, written and held by nobody.
async fn a_sub_agent(store: &Store, parent: Uuid) -> Uuid {
    store
        .create_child_session_for_test(
            parent,
            None,
            Vec::new(),
            None,
            "read".to_string(),
            "test-profile".to_string(),
        )
        .await
        .expect("a sub-agent")
        .0
}

/// Whether `id`'s lock is refused as held.
fn is_held(store: &Store, id: Uuid) -> bool {
    matches!(store.lock_session(id), Err(MekaError::SessionLocked(locked)) if locked == id)
}

/// An owner's delete runs under the locks it asked for ahead of it: from the ask on no other
/// holder takes a sub-agent, and the delete takes none of them a second time, which a second
/// descriptor on a lock this process holds would refuse.
#[tokio::test]
async fn an_owner_s_delete_runs_under_the_sub_agents_locks_it_asked_for_ahead() {
    let store = Store::for_test().await;
    let root = bare_session(&store).await;
    let child = a_sub_agent(&store, root).await;
    let grandchild = a_sub_agent(&store, child).await;

    let held = store.lock_sub_agents(root, &[]).await.expect("asked");
    assert!(is_held(&store, child) && is_held(&store, grandchild));
    assert!(!is_held(&store, root), "the root's lock is its owner's");

    assert!(
        store
            .delete_session_holding(root, held)
            .await
            .expect("deleted under them")
    );
    for id in [root, child, grandchild] {
        assert!(!store.session_exists(id).await.expect("exists"), "{id}");
    }
}

/// A sub-agent an owner leaves out of its ask is left out with every sub-agent under it, however
/// deep, and the delete asks for each itself: one another holder has by then refuses the delete,
/// nothing deleted.
#[tokio::test]
async fn a_sub_agent_left_out_of_the_ask_is_asked_by_the_delete_with_those_under_it() {
    let store = Store::for_test().await;
    let root = bare_session(&store).await;
    let at_work = a_sub_agent(&store, root).await;
    let under = a_sub_agent(&store, at_work).await;
    let deeper = a_sub_agent(&store, under).await;
    let dormant = a_sub_agent(&store, root).await;

    let held = store
        .lock_sub_agents(root, &[at_work])
        .await
        .expect("asked");
    assert!(is_held(&store, dormant));
    for id in [under, deeper] {
        assert!(!is_held(&store, id), "{id} is left to its own holder");
    }
    let its_own = store.lock_session(at_work).expect("left to its holder");

    match store.delete_session_holding(root, held).await {
        Err(MekaError::SessionLocked(id)) => assert_eq!(id, at_work),
        other => panic!("expected SessionLocked, got {:?}", other.map(|_| "Ok(_)")),
    }
    for id in [root, at_work, under, deeper, dormant] {
        assert!(store.session_exists(id).await.expect("exists"), "{id}");
    }
    assert!(
        !is_held(&store, dormant),
        "a refused delete lets its locks go"
    );

    drop(its_own);
    assert!(store.delete_session(root).await.expect("deleted"));
}

/// A session with no rows, for tests that assert on exactly the rows they wrote.
async fn bare_session(store: &Store) -> Uuid {
    store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create session")
}

/// The stamps the turn sweep reads, set by hand: `UPDATE <table> SET <column> = ?1 WHERE id
/// = ?2`, so a test dates a row rather than waiting for it to age.
async fn stamp(store: &Store, sql: &'static str, at: String, id: String) {
    store
        .connection
        .call(move |connection| -> rusqlite::Result<()> {
            let changed = connection.execute(sql, rusqlite::params![at, id])?;
            assert_eq!(changed, 1, "{sql} must hit one row");
            Ok(())
        })
        .await
        .expect("stamp");
}

fn days_ago(days: i64) -> String {
    (chrono::Utc::now() - chrono::TimeDelta::days(days)).to_rfc3339()
}

fn thirty_days_ago() -> chrono::DateTime<chrono::Utc> {
    chrono::Utc::now() - chrono::TimeDelta::days(30)
}

/// A closed turn of one exchange, whose end is `ended_at`; the ids of its two rows.
async fn closed_turn(
    store: &Store,
    session: Uuid,
    words: &str,
    ended_at: String,
) -> (Uuid, Vec<i64>) {
    use meka_base::conversation::{Event, Message};
    let turn = Uuid::new_v4();
    store
        .turn_store()
        .open_turn(
            session,
            turn,
            meka_base::turn::TurnSource::Client,
            meka_base::permission::Permission::Read,
            &ended_at,
        )
        .await
        .expect("open");
    let mut rows = Vec::new();
    for event in [
        Event::Append(Message::user(words)),
        Event::Append(Message::assistant_text(format!("about {words}"))),
    ] {
        store
            .save_event(session, &event, Some(turn))
            .await
            .expect("save");
        rows.push(
            store
                .last_log_row(session)
                .await
                .expect("last row")
                .expect("a row"),
        );
    }
    store
        .turn_store()
        .close_turn(
            turn,
            &meka_base::turn::TurnEnding::succeeded(
                meka_base::conversation::StopReason::EndTurn,
                meka_base::turn::TurnUsage::default(),
            ),
        )
        .await
        .expect("close");
    stamp(
        store,
        "UPDATE turns SET ended_at = ?1 WHERE id = ?2",
        ended_at,
        turn.to_string(),
    )
    .await;
    (turn, rows)
}

/// A boundary row written between turns; its id.
async fn boundary(store: &Store, session: Uuid) -> i64 {
    use meka_base::conversation::{Event, Message};
    store
        .save_event(
            session,
            &Event::CompactBoundary {
                summary: Message::user("summary"),
                replaced_count: 2,
                record: meka_base::conversation::CompactionRecord::for_test(),
                loaded_tools_snapshot: Default::default(),
                checklist_snapshot: Default::default(),
            },
            None,
        )
        .await
        .expect("boundary");
    store
        .last_log_row(session)
        .await
        .expect("last row")
        .expect("a row")
}

async fn row_ids(store: &Store, session: Uuid) -> Vec<i64> {
    store
        .connection
        .call(move |connection| -> rusqlite::Result<Vec<i64>> {
            let mut statement =
                connection.prepare("SELECT id FROM messages WHERE session_id = ?1 ORDER BY id")?;
            let ids = statement
                .query_map([session.to_string()], |row| row.get(0))?
                .collect::<rusqlite::Result<Vec<i64>>>()?;
            Ok(ids)
        })
        .await
        .expect("rows")
}

async fn turn_ids(store: &Store, session: Uuid) -> Vec<Uuid> {
    store
        .turn_store()
        .load_turns(session)
        .await
        .expect("turns")
        .into_iter()
        .map(|turn| turn.id)
        .collect()
}

/// The sweep takes a turn that ended before the cutoff and lies before the latest boundary,
/// rows and record, and leaves a turn that ended inside the window where it is, so the model's
/// view and the recent history both read as before.
#[tokio::test]
async fn an_expired_turn_before_the_latest_boundary_goes_whole() {
    let store = Store::for_test().await;
    let session = bare_session(&store).await;
    let (old, old_rows) = closed_turn(&store, session, "old", days_ago(100)).await;
    let (recent, recent_rows) = closed_turn(&store, session, "recent", days_ago(1)).await;
    let boundary = boundary(&store, session).await;
    let (live, live_rows) = closed_turn(&store, session, "live", days_ago(1)).await;
    let view_before = format!("{:?}", store.load_view_events(session).await.expect("view"));

    let sweep = store
        .delete_expired_turns(thirty_days_ago(), None)
        .await
        .expect("sweep");

    assert_eq!(sweep, TurnSweep {
        turns: 1,
        rows: 2,
        sessions: [session].into()
    });
    let mut expected = recent_rows.clone();
    expected.push(boundary);
    expected.extend(live_rows);
    assert_eq!(row_ids(&store, session).await, expected);
    assert!(
        !row_ids(&store, session)
            .await
            .iter()
            .any(|id| old_rows.contains(id))
    );
    assert_eq!(turn_ids(&store, session).await, vec![recent, live]);
    assert!(!turn_ids(&store, session).await.contains(&old));
    assert_eq!(
        format!("{:?}", store.load_view_events(session).await.expect("view")),
        view_before,
        "the model's view is not the sweep's to touch"
    );
}

/// A turn's record goes only with the last row that names it, whichever side of the latest
/// boundary that row lies: an expired turn whose rows the sweep did not choose keeps its record
/// while they stand, as rows a compaction landing mid-sweep puts below its boundary do.
#[tokio::test]
async fn an_expired_turn_keeps_its_record_while_rows_the_sweep_did_not_choose_name_it() {
    use meka_base::conversation::{Event, Message};
    let store = Store::for_test().await;
    let session = bare_session(&store).await;
    // Dated now, the session's oldest row below the boundary is inside the window, so the sweep
    // chooses none of the rows under it.
    store
        .save_event(session, &Event::Append(Message::user("a note")), None)
        .await
        .expect("save");
    let (old, old_rows) = closed_turn(&store, session, "old", days_ago(100)).await;
    boundary(&store, session).await;

    let sweep = store
        .delete_expired_turns(thirty_days_ago(), None)
        .await
        .expect("sweep");

    assert_eq!(sweep, TurnSweep::default());
    let remaining = row_ids(&store, session).await;
    assert!(old_rows.iter().all(|id| remaining.contains(id)));
    assert!(
        turn_ids(&store, session).await.contains(&old),
        "a turn's record went while its rows stand"
    );
}

/// A turn a compaction kept a copy of stays in history once the sweep takes its expired rows:
/// the copy, which history hid while those rows stood, is what it shows from then on, and the
/// search index takes its words. An expired turn the compaction summarized goes as before.
#[tokio::test]
async fn a_kept_turn_s_copy_stands_in_history_once_its_rows_are_swept() {
    use meka_base::conversation::{Event, Message};
    let store = Store::for_test().await;
    let session = bare_session(&store).await;
    let (_, summarized) = closed_turn(&store, session, "summarized", days_ago(100)).await;
    let (_, kept) = closed_turn(&store, session, "kept", days_ago(90)).await;
    let compaction = Event::CompactBoundary {
        summary: Message::user("summary"),
        replaced_count: 4,
        record: meka_base::conversation::CompactionRecord::for_test(),
        loaded_tools_snapshot: Default::default(),
        checklist_snapshot: Default::default(),
    };
    store
        .save_compaction(
            session,
            &compaction,
            &[Message::user("kept"), Message::assistant_text("about kept")],
            None,
        )
        .await
        .expect("compaction");

    store
        .delete_expired_turns(thirty_days_ago(), None)
        .await
        .expect("sweep");

    let remaining = row_ids(&store, session).await;
    assert!(!remaining.iter().any(|id| summarized.contains(id)));
    assert!(
        !remaining.iter().any(|id| kept.contains(id)),
        "{remaining:?}"
    );
    let indexed: i64 = store
        .connection
        .call(|connection| {
            connection.query_row(
                "SELECT COUNT(*) FROM messages_fts WHERE messages_fts MATCH 'about'",
                [],
                |row| row.get(0),
            )
        })
        .await
        .expect("count");
    assert_eq!(
        indexed, 1,
        "the copy's words are indexed once its row is gone"
    );
    let history: Vec<String> = store
        .load_history(session)
        .await
        .expect("history")
        .iter()
        .filter_map(|recorded| match &recorded.event {
            Event::Append(message) => Some(message.text_content()),
            _ => None,
        })
        .collect();
    assert_eq!(history, ["kept", "about kept"]);
}

/// A copy a compaction kept says two turns once it stands alone: the turn it was said in, and the
/// turn that wrote it, the one that compacted; an ordinary row says the same turn twice.
#[tokio::test]
async fn a_copy_standing_alone_says_the_turn_that_said_it_and_the_turn_that_wrote_it() {
    use meka_base::conversation::{Event, Message};
    let store = Store::for_test().await;
    let session = bare_session(&store).await;
    let (kept, _) = closed_turn(&store, session, "kept", days_ago(90)).await;
    let compacting = Uuid::new_v4();
    store
        .turn_store()
        .open_turn(
            session,
            compacting,
            meka_base::turn::TurnSource::Compaction,
            meka_base::permission::Permission::Read,
            &days_ago(2),
        )
        .await
        .expect("open");
    let compaction = Event::CompactBoundary {
        summary: Message::user("summary"),
        replaced_count: 2,
        record: meka_base::conversation::CompactionRecord::for_test(),
        loaded_tools_snapshot: Default::default(),
        checklist_snapshot: Default::default(),
    };
    store
        .save_compaction(
            session,
            &compaction,
            &[Message::user("kept"), Message::assistant_text("about kept")],
            Some(compacting),
        )
        .await
        .expect("compaction");
    let (recent, _) = closed_turn(&store, session, "recent", days_ago(1)).await;
    store
        .delete_expired_turns(thirty_days_ago(), None)
        .await
        .expect("sweep");

    let page = store
        .history_page(session, HistoryEdge::Before(None), 10)
        .await
        .expect("history");
    let turns: Vec<(String, Option<Uuid>, Option<Uuid>)> = page
        .entries
        .iter()
        .filter_map(|entry| match &entry.kind {
            HistoryKind::Message { message, .. } => {
                Some((message.text_content(), entry.turn_id, entry.written_in))
            }
            _ => None,
        })
        .collect();
    assert_eq!(turns, [
        ("kept".to_string(), Some(kept), Some(compacting)),
        ("about kept".to_string(), Some(kept), Some(compacting)),
        ("recent".to_string(), Some(recent), Some(recent)),
        ("about recent".to_string(), Some(recent), Some(recent)),
    ]);
}

/// Without a boundary the whole log is the model's view, so a session that was never compacted
/// keeps every turn however old it is.
#[tokio::test]
async fn a_session_never_compacted_keeps_every_turn_however_old() {
    let store = Store::for_test().await;
    let session = bare_session(&store).await;
    let (_, rows) = closed_turn(&store, session, "old", days_ago(100)).await;

    let sweep = store
        .delete_expired_turns(thirty_days_ago(), None)
        .await
        .expect("sweep");

    assert_eq!(sweep, TurnSweep::default());
    assert!(row_ids(&store, session).await.ends_with(&rows));
    assert_eq!(turn_ids(&store, session).await.len(), 1);
}

/// The latest boundary and everything after it are the view, whatever their age; an older
/// boundary before it is a row like any other and goes by its own stamp.
#[tokio::test]
async fn the_latest_boundary_and_the_view_after_it_stay_whatever_their_age() {
    let store = Store::for_test().await;
    let session = bare_session(&store).await;
    let first_boundary = boundary(&store, session).await;
    stamp(
        &store,
        "UPDATE messages SET created_at = ?1 WHERE id = ?2",
        days_ago(100),
        first_boundary.to_string(),
    )
    .await;
    let latest_boundary = boundary(&store, session).await;
    stamp(
        &store,
        "UPDATE messages SET created_at = ?1 WHERE id = ?2",
        days_ago(100),
        latest_boundary.to_string(),
    )
    .await;
    let (live, live_rows) = closed_turn(&store, session, "live", days_ago(100)).await;

    let sweep = store
        .delete_expired_turns(thirty_days_ago(), None)
        .await
        .expect("sweep");

    assert_eq!(sweep, TurnSweep {
        turns: 0,
        rows: 1,
        sessions: [session].into()
    });
    let mut expected = vec![latest_boundary];
    expected.extend(live_rows);
    assert_eq!(row_ids(&store, session).await, expected);
    assert_eq!(turn_ids(&store, session).await, vec![live]);
}

/// A compaction between two rounds of one turn puts a boundary inside it. The rows before the
/// boundary go when the turn is old enough; the rows after it are the view and stay, and the
/// record stays with them.
#[tokio::test]
async fn a_turn_split_by_a_compaction_inside_it_keeps_its_rows_after_the_boundary() {
    use meka_base::conversation::{Event, Message};
    let store = Store::for_test().await;
    let session = bare_session(&store).await;
    let (turn, early_rows) = closed_turn(&store, session, "early", days_ago(100)).await;
    let boundary = boundary(&store, session).await;
    store
        .save_event(
            session,
            &Event::Append(Message::assistant_text("after the boundary")),
            Some(turn),
        )
        .await
        .expect("save");
    let late_row = store
        .last_log_row(session)
        .await
        .expect("last row")
        .expect("a row");

    let sweep = store
        .delete_expired_turns(thirty_days_ago(), None)
        .await
        .expect("sweep");

    assert_eq!(sweep, TurnSweep {
        turns: 0,
        rows: 2,
        sessions: [session].into()
    });
    assert_eq!(row_ids(&store, session).await, vec![boundary, late_row]);
    assert!(
        !row_ids(&store, session)
            .await
            .iter()
            .any(|id| early_rows.contains(id))
    );
    assert_eq!(turn_ids(&store, session).await, vec![turn]);
}

/// A row no turn names (one written before turns were recorded, or whose turn record is
/// gone) is dated by its own stamp; a turn that no process closed is dated by its start.
#[tokio::test]
async fn rows_no_turn_names_and_turns_nobody_closed_go_by_the_stamp_they_have() {
    use meka_base::conversation::{Event, Message};
    let store = Store::for_test().await;
    let session = bare_session(&store).await;
    let mut ids = Vec::new();
    for (words, turn) in [("untracked", None), ("dangling", Some(Uuid::new_v4()))] {
        store
            .save_event(session, &Event::Append(Message::user(words)), turn)
            .await
            .expect("save");
        let id = store
            .last_log_row(session)
            .await
            .expect("last row")
            .expect("a row");
        stamp(
            &store,
            "UPDATE messages SET created_at = ?1 WHERE id = ?2",
            days_ago(100),
            id.to_string(),
        )
        .await;
        ids.push(id);
    }
    store
        .save_event(
            session,
            &Event::Append(Message::user("untracked but recent")),
            None,
        )
        .await
        .expect("save");
    let recent_untracked = store
        .last_log_row(session)
        .await
        .expect("last row")
        .expect("a row");
    // Opened a hundred days ago and never closed: the process died under it.
    let crashed = Uuid::new_v4();
    store
        .turn_store()
        .open_turn(
            session,
            crashed,
            meka_base::turn::TurnSource::Client,
            meka_base::permission::Permission::Read,
            &days_ago(100),
        )
        .await
        .expect("open");
    store
        .save_event(
            session,
            &Event::Append(Message::user("crashed")),
            Some(crashed),
        )
        .await
        .expect("save");
    let boundary = boundary(&store, session).await;

    let sweep = store
        .delete_expired_turns(thirty_days_ago(), None)
        .await
        .expect("sweep");

    assert_eq!(sweep, TurnSweep {
        turns: 1,
        rows: 3,
        sessions: [session].into()
    });
    assert_eq!(row_ids(&store, session).await, vec![
        recent_untracked,
        boundary
    ]);
    assert!(turn_ids(&store, session).await.is_empty());
}

/// Scoped to one session, the sweep is that session's turn-start housekeeping and leaves
/// every other session as the store-wide sweep will find it.
#[tokio::test]
async fn a_scoped_sweep_leaves_other_sessions_alone() {
    let store = Store::for_test().await;
    let swept = bare_session(&store).await;
    let other = bare_session(&store).await;
    for session in [swept, other] {
        closed_turn(&store, session, "old", days_ago(100)).await;
        boundary(&store, session).await;
    }
    let other_rows = row_ids(&store, other).await;

    let sweep = store
        .delete_expired_turns(thirty_days_ago(), Some(swept))
        .await
        .expect("sweep");

    assert_eq!(sweep, TurnSweep {
        turns: 1,
        rows: 2,
        sessions: [swept].into()
    });
    assert_eq!(row_ids(&store, swept).await.len(), 1, "the boundary alone");
    assert_eq!(row_ids(&store, other).await, other_rows);
    assert_eq!(turn_ids(&store, other).await.len(), 1);
}

/// A sweep reads a session's rows only once its oldest row below the boundary is expired,
/// since rows are appended in time order. The one row that can be older than an earlier one,
/// a boundary a compaction wrote inside a turn, waits for that turn's end to age and goes with
/// its rows. Pinned so the slack stays deliberate.
#[tokio::test]
async fn a_sweep_reads_nothing_while_the_oldest_row_is_inside_the_window() {
    use meka_base::conversation::{Event, Message};
    let store = Store::for_test().await;
    let session = bare_session(&store).await;
    let (turn, turn_rows) = closed_turn(&store, session, "fresh", days_ago(1)).await;
    let inner_boundary = boundary(&store, session).await;
    stamp(
        &store,
        "UPDATE messages SET created_at = ?1 WHERE id = ?2",
        days_ago(100),
        inner_boundary.to_string(),
    )
    .await;
    store
        .save_event(
            session,
            &Event::Append(Message::assistant_text("more")),
            Some(turn),
        )
        .await
        .expect("save");
    let latest = boundary(&store, session).await;

    for scope in [Some(session), None] {
        let sweep = store
            .delete_expired_turns(thirty_days_ago(), scope)
            .await
            .expect("sweep");
        assert_eq!(sweep, TurnSweep::default(), "the oldest row is a day old");
    }
    assert!(row_ids(&store, session).await.contains(&inner_boundary));

    stamp(
        &store,
        "UPDATE turns SET ended_at = ?1 WHERE id = ?2",
        days_ago(100),
        turn.to_string(),
    )
    .await;
    let sweep = store
        .delete_expired_turns(thirty_days_ago(), Some(session))
        .await
        .expect("sweep");
    // The turn's three rows and the boundary inside it, all below the latest boundary.
    assert_eq!(
        sweep,
        TurnSweep {
            turns: 1,
            rows: 4,
            sessions: [session].into()
        },
        "{turn_rows:?}"
    );
    assert_eq!(row_ids(&store, session).await, vec![latest]);
}

/// An inbox item or a background outcome is dated by when it left the pending state, since
/// that is when a turn consumed its words; one still pending is a turn's to deliver.
#[tokio::test]
async fn what_a_deleted_turn_consumed_goes_with_it_and_what_waits_stays() {
    use meka_base::{
        conversation::{Event, InboxClass, Message},
        task::{BackgroundTask, TaskStatus},
    };

    use crate::inbox::NewInboxItem;
    let store = Store::for_test().await;
    let session = bare_session(&store).await;
    let inbox = store.inbox_store();
    let mut items = Vec::new();
    for body in [
        "delivered long ago",
        "withdrawn long ago",
        "pending",
        "delivered today",
    ] {
        let item =
            NewInboxItem::from_parts(session, InboxClass::Followup, None, body).expect("a body");
        items.push(inbox.enqueue(item).await.expect("enqueue").id);
    }
    let (delivered_old, withdrawn_old, pending_old, delivered_new) =
        (items[0], items[1], items[2], items[3]);
    store
        .save_event_marking_inbox(
            session,
            &Event::Append(Message::user("carrying two")),
            &[delivered_old, delivered_new],
            None,
        )
        .await
        .expect("append");
    inbox.mark_delivered(session).await.expect("deliver");
    inbox
        .withdraw(withdrawn_old, None, None)
        .await
        .expect("withdraw");
    for (column, id) in [
        ("delivered_at", delivered_old),
        ("withdrawn_at", withdrawn_old),
        ("created_at", pending_old),
    ] {
        let sql = match column {
            "delivered_at" => "UPDATE inbox_items SET delivered_at = ?1 WHERE id = ?2",
            "withdrawn_at" => "UPDATE inbox_items SET withdrawn_at = ?1 WHERE id = ?2",
            _ => "UPDATE inbox_items SET created_at = ?1 WHERE id = ?2",
        };
        stamp(&store, sql, days_ago(100), id.to_string()).await;
    }
    let background = store.background_store();
    let task = |id: &str| BackgroundTask {
        id: id.to_string(),
        session_id: session,
        tool: "shell_execute".to_string(),
        label: id.to_string(),
        status: TaskStatus::Running,
        outcome: None,
        scratchpad_entry: None,
        started_at: chrono::Utc::now(),
        finished_at: None,
        announced_at: None,
        delivered_at: None,
        subagent_id: None,
    };
    for id in ["delivered-old", "finished-undelivered", "running"] {
        background
            .start_background_task(&task(id))
            .await
            .expect("start");
    }
    for id in ["delivered-old", "finished-undelivered"] {
        background
            .finish_background_task(id, TaskStatus::Completed, Some("out".to_string()), None)
            .await
            .expect("finish");
    }
    background
        .mark_background_tasks_delivered(&["delivered-old".to_string()])
        .await
        .expect("deliver");
    stamp(
        &store,
        "UPDATE background_tasks SET delivered_at = ?1 WHERE id = ?2",
        days_ago(100),
        "delivered-old".to_string(),
    )
    .await;
    stamp(
        &store,
        "UPDATE background_tasks SET finished_at = ?1 WHERE id = ?2",
        days_ago(100),
        "finished-undelivered".to_string(),
    )
    .await;

    store
        .delete_expired_turns(thirty_days_ago(), None)
        .await
        .expect("sweep");

    assert!(inbox.get(delivered_old).await.expect("get").is_none());
    assert!(inbox.get(withdrawn_old).await.expect("get").is_none());
    assert!(inbox.get(pending_old).await.expect("get").is_some());
    assert!(inbox.get(delivered_new).await.expect("get").is_some());
    let mut remaining: Vec<String> = background
        .list_background_tasks(session)
        .await
        .expect("list")
        .into_iter()
        .map(|task| task.id)
        .collect();
    remaining.sort();
    assert_eq!(remaining, vec!["finished-undelivered", "running"]);
}

/// The words of a deleted turn leave the search index with its rows, and an image only it
/// carried leaves the blob table.
#[tokio::test]
async fn the_search_index_and_the_blobs_forget_a_deleted_turn() {
    use meka_base::{
        conversation::{Event, Message},
        image::ImageSource,
    };
    let store = Store::for_test().await;
    let session = bare_session(&store).await;
    let turn = Uuid::new_v4();
    store
        .turn_store()
        .open_turn(
            session,
            turn,
            meka_base::turn::TurnSource::Client,
            meka_base::permission::Permission::Read,
            &days_ago(100),
        )
        .await
        .expect("open");
    store
        .save_event(
            session,
            &Event::Append(Message::user_with_images("xylophone marmalade", vec![
                ImageSource::Base64 {
                    media_type: "image/png".to_string(),
                    data: "aGVsbG8=".to_string(),
                },
            ])),
            Some(turn),
        )
        .await
        .expect("save");
    let hash = blobs::content_hash(b"hello");
    boundary(&store, session).await;
    assert_eq!(
        store
            .search_sessions(
                "xylophone",
                10,
                SessionReach::Store(crate::SessionFilter {
                    include_children: false,
                    ..Default::default()
                })
            )
            .await
            .expect("search")
            .len(),
        1
    );
    assert_eq!(
        store
            .load_blobs(vec![hash.clone()])
            .await
            .expect("blobs")
            .len(),
        1
    );

    store
        .delete_expired_turns(thirty_days_ago(), None)
        .await
        .expect("sweep");

    assert!(
        store
            .search_sessions(
                "xylophone",
                10,
                SessionReach::Store(crate::SessionFilter {
                    include_children: false,
                    ..Default::default()
                })
            )
            .await
            .expect("search")
            .is_empty()
    );
    assert!(
        store
            .load_blobs(vec![hash])
            .await
            .expect("blobs")
            .is_empty()
    );
}

/// The check that decides whether a compaction has to run first: true for an expired turn in
/// the view, whether closed or crashed; never for the boundary row, the open turn, or turns
/// below the view, which the sweep can take as they are.
#[tokio::test]
async fn the_view_holds_an_expired_turn_only_when_one_lies_at_or_after_the_boundary() {
    use meka_base::conversation::{Event, Message};
    let store = Store::for_test().await;
    let cutoff = thirty_days_ago();
    let holds = |session| {
        let store = store.clone();
        async move {
            store
                .view_holds_a_turn_older_than(session, cutoff)
                .await
                .expect("check")
        }
    };

    let never_compacted = bare_session(&store).await;
    closed_turn(&store, never_compacted, "old", days_ago(100)).await;
    assert!(holds(never_compacted).await, "the whole log is the view");

    let compacted = bare_session(&store).await;
    closed_turn(&store, compacted, "old", days_ago(100)).await;
    let boundary_row = boundary(&store, compacted).await;
    stamp(
        &store,
        "UPDATE messages SET created_at = ?1 WHERE id = ?2",
        days_ago(100),
        boundary_row.to_string(),
    )
    .await;
    assert!(
        !holds(compacted).await,
        "an old turn below the view and an old boundary heading it are not reasons"
    );
    closed_turn(&store, compacted, "fresh", days_ago(1)).await;
    assert!(!holds(compacted).await);
    let open = Uuid::new_v4();
    store
        .turn_store()
        .open_turn(
            compacted,
            open,
            meka_base::turn::TurnSource::Client,
            meka_base::permission::Permission::Read,
            &chrono::Utc::now().to_rfc3339(),
        )
        .await
        .expect("open");
    store
        .save_event(compacted, &Event::Append(Message::user("now")), Some(open))
        .await
        .expect("save");
    assert!(!holds(compacted).await, "the turn in flight is not old");
    closed_turn(&store, compacted, "aged in the view", days_ago(100)).await;
    assert!(holds(compacted).await);

    let crashed_in_view = bare_session(&store).await;
    boundary(&store, crashed_in_view).await;
    let crashed = Uuid::new_v4();
    store
        .turn_store()
        .open_turn(
            crashed_in_view,
            crashed,
            meka_base::turn::TurnSource::Client,
            meka_base::permission::Permission::Read,
            &days_ago(100),
        )
        .await
        .expect("open");
    store
        .save_event(
            crashed_in_view,
            &Event::Append(Message::user("x")),
            Some(crashed),
        )
        .await
        .expect("save");
    assert!(
        holds(crashed_in_view).await,
        "a turn nobody closed is dated by its start"
    );
}

/// Every door that mints a row records the project it was given, every reader hands it
/// back, and the operator's doors filter, count and move by it.
#[tokio::test]
async fn sessions_record_their_project_and_the_doors_filter_count_and_move_by_it() {
    let store = Store::for_test().await;
    store.add_project("webdev").await.expect("the project");
    let plain = store
        .create_session(None, "profile")
        .await
        .expect("a session on no project");
    let on_web = store
        .create_session_in_project_for_test(None, "profile", "webdev")
        .await
        .expect("a session on webdev");
    let (child, _lock) = store
        .create_child_session(
            on_web,
            None,
            Vec::new(),
            None,
            "read".to_string(),
            "profile".to_string(),
            "webdev".to_string(),
            |_| {},
        )
        .await
        .expect("a sub-agent of it");
    let info = |id: Uuid| {
        let store = store.clone();
        async move {
            store
                .session_info(id)
                .await
                .expect("info")
                .expect("row")
                .project
        }
    };
    assert_eq!(info(plain).await, "");
    assert_eq!(info(on_web).await, "webdev");
    assert_eq!(info(child).await, "webdev");
    assert_eq!(
        store.recorded_project(on_web).await.expect("recorded"),
        Some("webdev".to_string())
    );
    assert_eq!(
        store
            .recorded_project(Uuid::new_v4())
            .await
            .expect("recorded"),
        None
    );

    // `-c --project` continues the latest root session on the project, never the sub-agent
    // that touched its row last and never a session elsewhere.
    assert_eq!(
        store.last_session_id(Some("webdev")).await.expect("last"),
        Some(on_web)
    );
    assert_eq!(
        store.last_session_id(Some("movie")).await.expect("last"),
        None
    );
    assert_eq!(
        store.last_session_id(Some("")).await.expect("last"),
        Some(plain)
    );
    let listed = |project: Option<&str>| {
        let store = store.clone();
        let project = project.map(str::to_string);
        async move {
            store
                .list_sessions(10, None, &SessionFilter {
                    project,
                    ..SessionFilter::default()
                })
                .await
                .expect("list")
                .0
                .into_iter()
                .map(|summary| summary.id)
                .collect::<Vec<_>>()
        }
    };
    assert_eq!(listed(Some("webdev")).await, [on_web]);
    assert_eq!(listed(Some("")).await, [plain]);
    assert_eq!(listed(None).await.len(), 2);

    // A fork continues the conversation in the same project.
    let forked = store
        .fork_session_for_test(on_web, ForkOverrides::default())
        .await
        .expect("fork")
        .expect("source exists");
    assert_eq!(info(forked).await, "webdev");

    // A patch moves a session onto a project or off one, and moves `updated_at` with it,
    // since what the session runs as has changed.
    let before = store.session_info(plain).await.expect("info").expect("row");
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    store
        .update_session(plain, SessionPatch {
            project: Some("webdev".to_string()),
            ..SessionPatch::default()
        })
        .await
        .expect("move onto");
    let after = store.session_info(plain).await.expect("info").expect("row");
    assert_eq!(after.project, "webdev");
    assert!(
        after.updated_at > before.updated_at,
        "a move touches the row"
    );
    store
        .update_session(plain, SessionPatch {
            project: Some(String::new()),
            ..SessionPatch::default()
        })
        .await
        .expect("move off");
    assert_eq!(info(plain).await, "");
}

/// A moved row whose id is not one Meka wrote fails the rename rather than going unannounced:
/// the ids answered are the rows moved.
#[tokio::test]
async fn a_profile_rename_refuses_a_session_row_whose_id_is_not_an_id() {
    let store = Store::for_test().await;
    let root = store
        .create_session(None, "old".to_string())
        .await
        .expect("root");
    store
        .connection
        .call(move |connection| {
            connection.execute("UPDATE sessions SET id = 'not-an-id' WHERE id = ?1", [
                root.to_string()
            ])
        })
        .await
        .expect("a hand edit");
    let error = store
        .rename_profile("old", "new")
        .await
        .expect_err("the row cannot be announced");
    assert!(error.to_string().contains("failed to rename"), "{error}");
    assert_eq!(
        store.count_sessions_on_profile("old").await.expect("count"),
        1,
        "nothing moved"
    );
}

/// What a rename onto a name would move off it: a root session recording it, and a sub-agent
/// pinned to it, named by the root of its tree; never a sub-agent that follows its parent,
/// which runs on the parent's profile whatever its row records. And an undo puts back what the
/// rename moved and nothing that recorded the name before it ran.
#[tokio::test]
async fn a_rename_counts_what_runs_on_the_name_and_its_undo_puts_back_what_it_moved() {
    let store = Store::for_test().await;
    let follower_root = store
        .create_session(None, "other".to_string())
        .await
        .expect("root");
    let (follower, _lock) = store
        .create_child_session_for_test(
            follower_root,
            None,
            Vec::new(),
            Some("{}".to_string()),
            "read".to_string(),
            "new".to_string(),
        )
        .await
        .expect("a worker following its parent");
    assert_eq!(
        store
            .sessions_run_on_profile_name("new")
            .await
            .expect("read"),
        RunOnName::default(),
        "a follower runs on its parent's profile"
    );

    let pinned_root = store
        .create_session(None, "other".to_string())
        .await
        .expect("root");
    let (pinned, _lock) = store
        .create_child_session_for_test(
            pinned_root,
            None,
            Vec::new(),
            Some(r#"{"profile":"new"}"#.to_string()),
            "read".to_string(),
            "new".to_string(),
        )
        .await
        .expect("a pinned worker");
    let (_, _lock) = store
        .create_child_session_for_test(
            pinned,
            None,
            Vec::new(),
            Some(r#"{"profile":"new"}"#.to_string()),
            "read".to_string(),
            "new".to_string(),
        )
        .await
        .expect("a pinned worker under it");
    assert_eq!(
        store
            .sessions_run_on_profile_name("new")
            .await
            .expect("read"),
        RunOnName {
            roots: 0,
            pinned_under: vec![pinned_root],
        }
    );
    store
        .create_session(None, "new".to_string())
        .await
        .expect("a root on the name");
    assert_eq!(
        store
            .sessions_run_on_profile_name("new")
            .await
            .expect("read")
            .roots,
        1
    );

    let old = store
        .create_session(None, "old".to_string())
        .await
        .expect("a root on the old name");
    let moved_since = store
        .create_session(None, "old".to_string())
        .await
        .expect("a root a PATCH moves after the rename");
    let moved = store.rename_profile("old", "new").await.expect("rename");
    assert_eq!(moved.sessions.len(), 2);
    store
        .update_session(moved_since, SessionPatch {
            profile: Some("elsewhere".to_string()),
            ..SessionPatch::default()
        })
        .await
        .expect("a PATCH between the rename and its undo");
    store.undo_profile_move(moved, "old").await.expect("undo");
    assert_eq!(
        store.recorded_profile(old).await.expect("read").as_deref(),
        Some("old")
    );
    assert_eq!(
        store
            .recorded_profile(follower)
            .await
            .expect("read")
            .as_deref(),
        Some("new"),
        "a row that recorded the new name before the rename is not carried onto the old one"
    );
    assert_eq!(
        store
            .recorded_profile(moved_since)
            .await
            .expect("read")
            .as_deref(),
        Some("elsewhere"),
        "a move made after the rename is the later act, and stands"
    );
}

/// The bearer-token fingerprint session `id`'s row records, read off the row: no reader of the
/// store hands it back.
async fn token_of(store: &Store, id: Uuid) -> Option<String> {
    let id = id.to_string();
    store
        .call_for_test(move |connection| {
            connection.query_row("SELECT token_id FROM sessions WHERE id = ?1", [id], |row| {
                row.get(0)
            })
        })
        .await
}

/// A compaction answers each row's position by what the row is: its boundary, a copy for each
/// message it was handed, and apart from them the repair it writes after the copies when the view
/// had rewritten a kept message in place.
#[tokio::test]
async fn a_compaction_answers_each_row_s_position_by_what_it_is() {
    use meka_base::conversation::{CompactionRecord, Event, Message};
    let store = Store::for_test().await;
    let id = plain_session(&store, "hello").await;
    // The view rewrites the prompt in place, as a degrade or a redaction does.
    let rewritten = Message::user("hello, as the view rewrote it");
    store
        .save_event(
            id,
            &Event::Repair {
                replaced_count: 1,
                messages: vec![rewritten.clone()],
            },
            None,
        )
        .await
        .expect("the repair");
    let boundary = Event::CompactBoundary {
        summary: Message::user("the summary"),
        replaced_count: 1,
        loaded_tools_snapshot: Default::default(),
        checklist_snapshot: Default::default(),
        record: CompactionRecord::for_test(),
    };
    let kept = vec![rewritten];

    let rows = store
        .save_compaction(id, &boundary, &kept, None)
        .await
        .expect("the compaction");

    assert_eq!(rows.copies.len(), kept.len(), "{rows:?}");
    let log = store
        .load_view_events_with_stamps(id)
        .await
        .expect("the view's rows");
    let kind_at = |position: i64| {
        log.iter()
            .find(|(stamp, _)| stamp.id == position)
            .map(|(stamp, event)| match event {
                Event::CompactBoundary { .. } => "boundary",
                Event::Append(_) if stamp.copy_of.is_some() => "copy",
                Event::Repair { .. } => "repair",
                _ => "other",
            })
    };
    assert_eq!(kind_at(rows.boundary), Some("boundary"));
    assert_eq!(kind_at(rows.copies[0]), Some("copy"));
    let repair = rows
        .repair
        .expect("the view had rewritten the kept message");
    assert_eq!(kind_at(repair), Some("repair"));
    assert_eq!(
        log.last().map(|(stamp, _)| stamp.id),
        Some(repair),
        "the log ends on it"
    );
}
