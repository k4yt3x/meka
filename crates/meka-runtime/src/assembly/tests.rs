use super::*;

/// A row whose counters cannot be read refuses the session rather than handing it fresh ones,
/// which the session's next turn would save over the row.
#[tokio::test]
async fn a_session_whose_counters_cannot_be_read_is_refused() {
    let store = meka_store::Store::for_test().await;
    let id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create");
    assert!(session_stats_for(&store, Some(id)).await.is_ok());
    store
        .run_sql_for_test(&format!(
            "UPDATE sessions SET tools_used = 'not json' WHERE id = '{id}'"
        ))
        .await;
    assert!(session_stats_for(&store, Some(id)).await.is_err());
}

/// Both arms, against real rows rather than a fabricated `parent_id`.
///
/// The refusal is what keeps a sub-agent's spawn terms meaningful, so a predicate that answered
/// wrongly in either direction is serious in both directions: admitting a sub-agent reopens the
/// escalation, and refusing a root session would break every host at once.
///
/// `None` is asserted too, because that is what every fresh session passes and a check that
/// tried to read a row for it would refuse the case it exists to allow.
#[tokio::test]
async fn a_session_another_one_spawned_cannot_be_built_as_a_plain_agent() {
    let manager = meka_store::Store::for_test().await;
    let parent = manager
        .create_session(None, "profile")
        .await
        .expect("a root session");
    let (sub_agent, _lock) = manager
        .create_child_session_for_test(
            parent,
            None,
            Vec::new(),
            None,
            "read".to_string(),
            "profile".to_string(),
        )
        .await
        .expect("a sub-agent of that session");

    refuse_a_spawned_session(&manager, None)
        .await
        .expect("a session that does not exist yet has nothing to refuse");
    refuse_a_spawned_session(&manager, Some(parent))
        .await
        .expect("a root session is the ordinary case and must be admitted");

    let error = refuse_a_spawned_session(&manager, Some(sub_agent))
        .await
        .expect_err("a session with a parent cannot be built as a plain agent");
    assert!(
        matches!(
            Some(&error),
            Some(meka_base::error::MekaError::SessionNotDrivable(_))
        ),
        "the refusal has to be the variant the HTTP layer answers 422 for: {error}"
    );
    // Both ids and the way through, because a client handed a sub-agent's id may not know what
    // spawned it, and "no" without a remedy sends it looking for a bug in Meka.
    let text = error.to_string();
    assert!(
        text.contains(&sub_agent.to_string())
            && text.contains(&parent.to_string())
            && text.contains("agent_followup"),
        "the refusal must name the sub-agent, its parent, and the door that can: {text}"
    );
}

/// A sub-agent whose parent did not survive an import is still a sub-agent.
///
/// `session export` on a sub-agent alone writes a `parent_id` pointing outside the archive, and
/// `import_sessions` resolves an unknown parent to `NULL` while copying `subagent_spec_json`
/// verbatim. Keying the refusal on the parent alone would therefore leave export-then-import as
/// a two-command promotion of a sub-agent into a drivable root session -- the same laundering
/// `fork_session` guards against by carrying the spawn terms, one door over, and reproducible
/// with a real shell.
///
/// The spec is the fact worth refusing on: a row holding the terms another session spawned it
/// under is a sub-agent's conversation whether or not the link survived.
#[tokio::test]
async fn spawn_terms_without_a_parent_are_still_a_sub_agent() {
    let manager = meka_store::Store::for_test().await;
    // Written through the real importer, because that is the only door that produces this
    // shape: `plan_import` resolves a parent outside the archive to `None` and carries
    // `subagent_spec_json` regardless.
    let orphaned = uuid::Uuid::new_v4();
    manager
        .import_sessions(
            vec![meka_store::ImportSessionRecord::for_test(
                orphaned,
                "2026-08-31T00:00:00Z".to_string(),
                Some("{\"tools\":[]}".to_string()),
            )],
            Vec::new(),
        )
        .await
        .expect("the archive a lone sub-agent exports to");

    let error = refuse_a_spawned_session(&manager, Some(orphaned))
        .await
        .expect_err("spawn terms with no parent are what an imported sub-agent looks like");
    assert!(
        matches!(
            Some(&error),
            Some(meka_base::error::MekaError::SessionNotDrivable(_))
        ),
        "the same refusal the parented case gets: {error}"
    );
    let text = error.to_string();
    assert!(
        text.contains(&orphaned.to_string()) && !text.contains("agent_followup"),
        "there is no parent to point at, so it must not name a door that is not there: {text}"
    );
}

/// A resumed session opens where it was recorded. At `workspace` that directory is also the
/// writable boundary, so adopting the shell's would widen it behind the user's back.
#[test]
fn a_resume_prefers_the_recorded_directory_over_the_launch_directory() {
    let temp = tempfile::tempdir().expect("tempdir");
    let recorded = temp.path().join("project");
    let launch = temp.path().join("elsewhere");
    std::fs::create_dir_all(&recorded).expect("recorded dir");
    std::fs::create_dir_all(&launch).expect("launch dir");

    assert_eq!(
        resume_working_directory(Some(recorded.clone()), &launch, None),
        recorded,
    );
}

/// The two cases that have to keep the run going: a row carrying no directory (an imported
/// archive may omit it) and one naming a directory that has since been removed.
#[test]
fn a_resume_falls_back_to_the_launch_directory_when_the_recording_cannot_serve() {
    let temp = tempfile::tempdir().expect("tempdir");
    let launch = temp.path().join("elsewhere");
    std::fs::create_dir_all(&launch).expect("launch dir");

    assert_eq!(resume_working_directory(None, &launch, None), launch);
    assert_eq!(
        resume_working_directory(Some(temp.path().join("gone")), &launch, None),
        launch,
    );
    // A file is not a directory to open in either, and `is_dir` is what separates them.
    let file = temp.path().join("a-file");
    std::fs::write(&file, b"x").expect("write file");
    assert_eq!(resume_working_directory(Some(file), &launch, None), launch);
}

/// What a person typed is swept by the shorter of the two windows: an entry older than the
/// turn window goes, one younger stays, and with neither window set nothing is swept.
#[tokio::test]
async fn recall_is_swept_by_the_shorter_window() {
    let temp = tempfile::tempdir().expect("tempdir");
    let path = temp.path().join("meka.db");
    let store = Store::open(
        &path,
        &Default::default(),
        meka_base::clock::Clock::system(),
    )
    .await
    .expect("a migrated store");
    let recall =
        meka_store::recall::RecallStore::open(&path, 100, store.clock().clone()).expect("recall");
    recall.append("ten days ago").expect("append");
    recall.append("three days ago").expect("append");
    let raw = rusqlite::Connection::open(&path).expect("open");
    for (line, days) in [("ten days ago", 10), ("three days ago", 3)] {
        raw.execute(
            "UPDATE recall_entries SET created_at = ?1 WHERE command_line = ?2",
            rusqlite::params![
                (chrono::Utc::now() - chrono::TimeDelta::days(days)).to_rfc3339(),
                line
            ],
        )
        .expect("date the entry");
    }
    let day = std::time::Duration::from_secs(86_400);

    sweep_expired(RetentionWindows::default(), &store, None, |_| {})
        .await
        .expect("sweep");
    assert_eq!(recall.recent(0).expect("read").len(), 2);

    sweep_expired(
        RetentionWindows {
            sessions: Some(30 * day),
            turns: Some(7 * day),
        },
        &store,
        None,
        |_| {},
    )
    .await
    .expect("sweep");
    assert_eq!(recall.recent(0).expect("read"), ["three days ago"]);
}

/// A session another process deletes lets go of its MCP resource subscriptions here within the
/// hour, with no retention window set: nothing tells this process of the deletion, and the hourly
/// round asks the store which holders it still has.
#[tokio::test(start_paused = true)]
async fn a_session_another_process_deletes_lets_go_of_its_resource_subscriptions_within_the_hour() {
    use crate::process::tests::{Install, Scripts, stored};

    let install = Install::with(
        "\n[[mcp.servers]]\nname = \"srv\"\ntransport = \"stdio\"\ncommand = \"true\"\ndisabled = \
         true\n",
    );
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let manager = runtime.assembly().mcp_manager.clone().expect("a client");
    let entry = manager.server_entry("srv").expect("the server's entry");
    let id = stored(&install, &runtime).await;
    entry.hold_for_test(id, "file:///a");
    // Deleted as another process deletes it: through the store, telling nothing here.
    assert!(store.delete_session(id).await.expect("deleted"));
    assert!(manager.subscription_holders().contains(&id), "nothing told");

    tokio::time::sleep(EXPIRY_SWEEP_INTERVAL).await;
    // The round's reads run on the store's own thread, each answered ahead of the read here
    // queued behind it, so a few turns see the round through.
    let mut held = true;
    for _ in 0..50 {
        store.session_exists(id).await.expect("reads");
        tokio::task::yield_now().await;
        held = manager.subscription_holders().contains(&id);
        if !held {
            break;
        }
    }
    assert!(!held, "let go within the hour");
    assert!(
        entry.subscribed_uris_for_test().is_empty(),
        "nothing is left for the server to watch"
    );
}

/// A turn of `session` that ended a hundred days ago, under a compaction boundary written after
/// it: what a turn sweep of a shorter window takes.
async fn an_expired_turn(store: &Store, session: uuid::Uuid) {
    use meka_base::{
        conversation::{Event, Message},
        turn::{TurnEnding, TurnUsage},
    };

    let turn = uuid::Uuid::new_v4();
    let long_ago = (chrono::Utc::now() - chrono::TimeDelta::days(100)).to_rfc3339();
    store
        .turn_store()
        .open_turn(
            session,
            turn,
            meka_base::turn::TurnSource::Client,
            meka_base::permission::Permission::Read,
            &long_ago,
        )
        .await
        .expect("open");
    store
        .save_event_marking_inbox(
            session,
            &Event::Append(Message::user("old")),
            &[],
            Some(turn),
        )
        .await
        .expect("save");
    store
        .turn_store()
        .close_turn(
            turn,
            &TurnEnding::succeeded(
                meka_base::conversation::StopReason::EndTurn,
                TurnUsage::default(),
            ),
        )
        .await
        .expect("close");
    store
        .run_sql_for_test(&format!(
            "UPDATE turns SET ended_at = '{long_ago}' WHERE id = '{turn}'"
        ))
        .await;
    store
        .save_event_marking_inbox(
            session,
            &Event::CompactBoundary {
                summary: Message::user("summary"),
                replaced_count: 1,
                record: meka_base::conversation::CompactionRecord::for_test(),
                loaded_tools_snapshot: Default::default(),
                checklist_snapshot: Default::default(),
            },
            &[],
            None,
        )
        .await
        .expect("boundary");
}

/// Whether `feed` holds, now, the news that a sweep changed the session's history.
fn told_swept(feed: &mut crate::observer::Subscription) -> bool {
    use futures::FutureExt as _;
    std::iter::from_fn(|| feed.next().now_or_never().flatten()).any(|published| {
        matches!(&*published.event, crate::event::Event::HistoryChanged {
            because: crate::event::HistoryChange::Swept,
            ..
        })
    })
}

/// The store-wide turn sweep tells a session resident here whose history lost rows, as its own
/// sweep at a turn's start would: the sweep at startup and the one at the hour alike, since an
/// idle session runs no turn to sweep it.
#[tokio::test(start_paused = true)]
async fn the_store_wide_turn_sweep_tells_a_resident_session_whose_history_lost_rows() {
    use crate::process::tests::{Install, Scripts, stored, within};

    let install = Install::with("\n[session]\nturn_retention = \"30d\"\n");
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let resident = async || {
        let id = stored(&install, &runtime).await;
        let handle = runtime.session(id);
        let mut feed = within(handle.attach(crate::observer::Observer::default()))
            .await
            .expect("attached");
        told_swept(&mut feed);
        (id, handle, feed)
    };

    let (id, handle, mut feed) = resident().await;
    an_expired_turn(&store, id).await;
    within(runtime.sweep_expired()).await.expect("swept");
    // Answered after what the session was sent before it.
    within(handle.status()).await.expect("status");
    assert!(told_swept(&mut feed), "told by the sweep at startup");

    let (id, handle, mut feed) = resident().await;
    an_expired_turn(&store, id).await;
    tokio::time::sleep(EXPIRY_SWEEP_INTERVAL).await;
    // The round's reads run on the store's own thread, each answered ahead of the read here
    // queued behind it, so a few turns see the round through.
    let mut told = false;
    for _ in 0..50 {
        store.last_log_row(id).await.expect("reads");
        tokio::task::yield_now().await;
        within(handle.status()).await.expect("status");
        told = told_swept(&mut feed);
        if told {
            break;
        }
    }
    assert!(told, "told by the sweep at the hour");
}

/// A host that stays up re-applies the windows on the hour; what aged since startup goes at
/// the next tick. The one path the startup sweep does not cover, so the wiring is the test.
#[tokio::test(start_paused = true)]
async fn the_hourly_sweeper_takes_what_aged_since_startup() {
    let store = Store::for_test().await;
    let session = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create session");
    an_expired_turn(&store, session).await;
    assert_eq!(store.load_events(session).await.expect("load").len(), 2);

    let unset = spawn_expiry_sweeper(RetentionWindows::default(), store.clone(), None, |_| {});
    unset
        .await
        .expect("a sweeper with no window finishes at once");

    let sweeper = spawn_expiry_sweeper(
        RetentionWindows {
            sessions: None,
            turns: Some(std::time::Duration::from_secs(30 * 86_400)),
        },
        store.clone(),
        None,
        |_| {},
    );
    // Polled once before the clock moves, so the task takes its immediate first tick now and
    // the advance below is what fires the hourly one. Advanced first, the interval is created
    // after the move and the hourly tick fires only if the clock auto-advances while a store
    // reply is awaited, which is a race the runtime wins or loses by platform.
    tokio::task::yield_now().await;
    tokio::time::advance(EXPIRY_SWEEP_INTERVAL).await;
    // The sweep runs on the store's own thread, so give the task a few turns to finish it.
    let mut remaining = 2;
    for _ in 0..50 {
        tokio::task::yield_now().await;
        remaining = store.load_events(session).await.expect("load").len();
        if remaining == 1 {
            break;
        }
    }
    sweeper.abort();
    assert_eq!(remaining, 1, "the boundary alone is left");
}
