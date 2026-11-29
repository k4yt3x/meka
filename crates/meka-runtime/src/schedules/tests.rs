//! The schedules door and the port `schedule_cancel` cancels through, on the real engine, a script
//! per session, paused time.

use futures::FutureExt;
use meka_agent::testing::{call, tool_round};
use meka_base::{
    inbox::InboxState,
    schedule::{GatePredicate, GateProbe, Timing},
};
use meka_provider::mock::text_round;

use super::*;
use crate::{
    event::{Event, ReadFrom, Withdrawal},
    handle::SettingChange,
    process::{
        Serves,
        tests::{Install, Scripts, registered, says, stored, within},
    },
    session::tests::{fire_next, until_ended, watch},
    stream::{ProcessSubscription, Sharing},
};

// Fixtures.

/// A runtime over `install` whose sweep fires nothing, its sessions on `scripts`.
async fn runtime(install: &Install, scripts: &Arc<Scripts>) -> Runtime {
    install.open(scripts, Serves::Nothing).await.runtime
}

/// An hourly schedule of session `session`, due now.
async fn hourly(store: &Store, session: Uuid) -> Schedule {
    hourly_as(store, session, Uuid::new_v4().to_string()).await
}

/// [`hourly`], its id `id`.
async fn hourly_as(store: &Store, session: Uuid, id: String) -> Schedule {
    let now = store.clock().now();
    let schedule = Schedule {
        id,
        session_id: session,
        timing: Timing::parse_every("1h").expect("a timing"),
        prompt: "check the build".to_string(),
        gate: None,
        created_at: now,
        last_fired_at: None,
        next_fire_at: now,
        attempts: 0,
    };
    store
        .schedule_store()
        .create_schedule(&schedule, usize::MAX)
        .await
        .expect("created");
    schedule
}

/// An hourly schedule of session `session` and its fire, waiting and put off for an hour, so no
/// turn takes it meanwhile: the schedule and the fire's item.
async fn with_a_waiting_fire(store: &Store, session: Uuid) -> (Schedule, Uuid) {
    let schedule = hourly(store, session).await;
    let fire = fire_next(store, session).await.item_id;
    let later = store.clock().now() + chrono::Duration::hours(1);
    store
        .inbox_store()
        .defer_pending_for_test(&[fire], later, None)
        .await
        .expect("put off");
    (schedule, fire)
}

/// Each change of item `item` among `seen`: the state it was in, and the one it left.
fn told_of(seen: &[Arc<Event>], item: Uuid) -> Vec<(Option<InboxState>, InboxState)> {
    seen.iter()
        .filter_map(|event| match &**event {
            Event::Inbox(change) if change.item.id == item => {
                Some((change.was, change.item.state()))
            }
            _ => None,
        })
        .collect()
}

/// Each change of an inbox item `process` holds now: its session and whose it is, the item, the
/// state it was in, and the one it left.
fn announced(
    process: &mut ProcessSubscription,
) -> Vec<(Uuid, Sharing, Uuid, Option<InboxState>, InboxState)> {
    let mut told = Vec::new();
    while let Some(Some(published)) = process.next().now_or_never() {
        if let ProcessEvent::Inbox {
            session,
            whose,
            change,
        } = &*published.event
        {
            told.push((
                *session,
                *whose,
                change.item.id,
                change.was,
                change.item.state(),
            ));
        }
    }
    told
}

/// What a person at the session would plant: a prompt every hour.
fn every_hour(session: Uuid) -> NewSchedule {
    NewSchedule {
        session,
        prompt: "check the build".to_string(),
        timing: Timing::parse_every("1h").expect("a timing"),
        gate: None,
    }
}

/// A gate on `check`, firing when what it says changes.
fn gated(check: serde_json::Value) -> Option<(GateProbe, GatePredicate)> {
    Some((
        GateProbe::parse_request(Some(&check)).expect("a check"),
        GatePredicate::parse_request(None).expect("a predicate"),
    ))
}

/// Record session `session`'s level as `level` on its row alone, as a write behind its back.
async fn recorded_at(store: &Store, session: Uuid, level: Permission) {
    store
        .update_session(session, meka_store::SessionPatch {
            permission: Some(level),
            ..Default::default()
        })
        .await
        .expect("the row is written");
}

// A cancel, on each of its paths.

/// A tool's cancel in a session of the runtime tells the fire its schedule had waiting once, as
/// the cancel left it, though the tool emits `InboxWithdrawn` for the hosts not moved: on the
/// session's stream and, through it, on the process stream.
#[tokio::test(start_paused = true)]
async fn a_tool_cancel_tells_its_waiting_fire_withdrawn_once() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = runtime(&install, &scripts).await;
    let id = stored(&install, &runtime).await;
    let store = runtime.store_for_test();
    let (schedule, fire) = with_a_waiting_fire(&store, id).await;
    scripts.give(id, vec![
        tool_round(vec![call(
            "c1",
            "schedule_cancel",
            serde_json::json!({"id": schedule.short_id()}),
        )]),
        text_round("canceled"),
    ]);
    let handle = runtime.session(id);
    let mut events = watch(&handle).await;
    let mut process = runtime.subscribe(ReadFrom::Now);

    within(handle.start(says("cancel it")))
        .await
        .expect("admitted");
    let (seen, _) = until_ended(&mut events).await;

    assert_eq!(told_of(&seen, fire), [(
        Some(InboxState::Pending),
        InboxState::Withdrawn
    )]);
    assert_eq!(announced(&mut process), [(
        id,
        Sharing::Root,
        fire,
        Some(InboxState::Pending),
        InboxState::Withdrawn
    )]);
    assert!(
        store
            .schedule_store()
            .list_schedules(id)
            .await
            .expect("listed")
            .is_empty()
    );
}

/// A host's cancel of a schedule of a session resident here is made by the session, which tells
/// the fire once, as the cancel left it, the process stream told through it.
#[tokio::test(start_paused = true)]
async fn a_host_cancel_of_a_resident_session_s_schedule_is_told_by_the_session_once() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = runtime(&install, &scripts).await;
    let id = stored(&install, &runtime).await;
    let store = runtime.store_for_test();
    let (schedule, fire) = with_a_waiting_fire(&store, id).await;
    let handle = runtime.session(id);
    let mut events = watch(&handle).await;
    let mut process = runtime.subscribe(ReadFrom::Now);

    let canceled = within(runtime.schedules().cancel(schedule.short_id(), None))
        .await
        .expect("canceled");

    assert_eq!(canceled.id, schedule.id);
    let seen = crate::session::tests::waiting(&mut events);
    assert_eq!(told_of(&seen, fire), [(
        Some(InboxState::Pending),
        InboxState::Withdrawn
    )]);
    assert_eq!(announced(&mut process), [(
        id,
        Sharing::Root,
        fire,
        Some(InboxState::Pending),
        InboxState::Withdrawn
    )]);
}

/// A cancel of a schedule of a dormant session announces the fire it had waiting on the process
/// stream once, as the cancel left it.
#[tokio::test(start_paused = true)]
async fn a_dormant_cancel_announces_each_fire_withdrawn_once() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = runtime(&install, &scripts).await;
    let id = stored(&install, &runtime).await;
    let store = runtime.store_for_test();
    let (schedule, fire) = with_a_waiting_fire(&store, id).await;
    let mut process = runtime.subscribe(ReadFrom::Now);

    within(runtime.schedules().cancel(&schedule.id, None))
        .await
        .expect("canceled");

    assert_eq!(announced(&mut process), [(
        id,
        Sharing::Root,
        fire,
        Some(InboxState::Pending),
        InboxState::Withdrawn
    )]);
    assert!(!registered(&runtime, id), "nothing holds the session after");
}

/// A cancel of a schedule a dormant sub-agent's row holds, which no door makes but an older store
/// may hold, announces its fire as a sub-agent's, as the row records it.
#[tokio::test(start_paused = true)]
async fn a_dormant_sub_agent_s_cancel_announces_its_fire_as_a_sub_agent_s() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = runtime(&install, &scripts).await;
    let parent = stored(&install, &runtime).await;
    let store = runtime.store_for_test();
    let (child, lock) = store
        .create_child_session_for_test(
            parent,
            Some(install.work()),
            Vec::new(),
            None,
            "read".to_string(),
            "test-profile".to_string(),
        )
        .await
        .expect("a sub-agent's session");
    drop(lock);
    let (schedule, fire) = with_a_waiting_fire(&store, child).await;
    let mut process = runtime.subscribe(ReadFrom::Now);

    within(runtime.schedules().cancel(&schedule.id, None))
        .await
        .expect("canceled");

    assert_eq!(announced(&mut process), [(
        child,
        Sharing::Child,
        fire,
        Some(InboxState::Pending),
        InboxState::Withdrawn
    )]);
}

/// A fire a cancel withdrew is told withdrawn because somebody asked, as the store's write
/// answered it: what a dormant cancel and a tool's cancel tell.
#[tokio::test(start_paused = true)]
async fn a_fire_a_cancel_withdrew_is_told_withdrawn_as_asked() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = runtime(&install, &scripts).await;
    let id = stored(&install, &runtime).await;
    let store = runtime.store_for_test();
    let (schedule, fire) = with_a_waiting_fire(&store, id).await;
    let mut process = runtime.subscribe(ReadFrom::Now);

    within(runtime.schedules().cancel(&schedule.id, None))
        .await
        .expect("canceled");
    let withdrawals: Vec<Option<Withdrawal>> =
        std::iter::from_fn(|| process.next().now_or_never().flatten())
            .filter_map(|published| match &*published.event {
                ProcessEvent::Inbox { change, .. } if change.item.id == fire => {
                    Some(change.withdrawal)
                }
                _ => None,
            })
            .collect();
    assert_eq!(withdrawals, [Some(Withdrawal::Asked)]);
}

/// A dormant cancel holds a claim on its session until it has withdrawn the fire: nothing here
/// opens the session meanwhile, to read the fire as still waiting.
#[tokio::test(start_paused = true)]
async fn a_dormant_cancel_holds_its_session_s_claim_until_it_has_withdrawn() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = runtime(&install, &scripts).await;
    let id = stored(&install, &runtime).await;
    let store = runtime.store_for_test();
    let (schedule, _fire) = with_a_waiting_fire(&store, id).await;
    let (there, go_on) = runtime.catalog().hold_dormant_edit_for_test(id);

    let canceled = runtime.schedules().cancel(&schedule.id, None);
    within(there).await.expect("held");
    assert!(registered(&runtime, id), "the cancel holds a claim on it");
    drop(go_on);
    within(canceled).await.expect("canceled");
}

/// A dormant cancel takes no lock: a schedule of a session another process holds is canceled all
/// the same, and its fire is told on this process's stream.
#[tokio::test(start_paused = true)]
async fn a_dormant_cancel_of_a_session_another_process_holds_is_made_and_told() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = runtime(&install, &scripts).await;
    let id = stored(&install, &runtime).await;
    let store = runtime.store_for_test();
    let (schedule, fire) = with_a_waiting_fire(&store, id).await;
    let elsewhere = install.store_again().await;
    let _held = elsewhere
        .lock_session(id)
        .expect("another process holds it");
    let mut process = runtime.subscribe(ReadFrom::Now);

    within(runtime.schedules().cancel(&schedule.id, None))
        .await
        .expect("canceled");

    assert_eq!(announced(&mut process), [(
        id,
        Sharing::Root,
        fire,
        Some(InboxState::Pending),
        InboxState::Withdrawn
    )]);
}

/// A schedule gone between its resolution and the dormant cancel's delete is not found, and
/// nothing is told of it.
#[tokio::test(start_paused = true)]
async fn a_schedule_gone_before_a_dormant_cancel_deletes_it_is_not_found_and_tells_nothing() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = runtime(&install, &scripts).await;
    let id = stored(&install, &runtime).await;
    let store = runtime.store_for_test();
    let (schedule, _fire) = with_a_waiting_fire(&store, id).await;
    let (there, go_on) = runtime.catalog().hold_dormant_edit_for_test(id);
    let mut process = runtime.subscribe(ReadFrom::Now);

    let canceled = runtime.schedules().cancel(&schedule.id, None);
    within(there).await.expect("held");
    store
        .schedule_store()
        .delete_schedule(&schedule.id)
        .await
        .expect("deleted")
        .expect("there");
    drop(go_on);

    assert!(matches!(
        within(canceled).await,
        Err(MekaError::ScheduleNotFound { .. })
    ));
    assert_eq!(announced(&mut process), []);
}

/// A schedule whose row names no session, which only damage leaves, is canceled, and nothing is
/// told of it.
#[tokio::test(start_paused = true)]
async fn a_cancel_of_a_schedule_whose_row_names_no_session_is_made_and_tells_nothing() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = runtime(&install, &scripts).await;
    let id = stored(&install, &runtime).await;
    let store = runtime.store_for_test();
    let schedule = hourly(&store, id).await;
    store
        .run_sql_for_test(&format!(
            "PRAGMA foreign_keys = OFF; UPDATE schedules SET session_id = 'damaged' WHERE id = \
             '{}'; PRAGMA foreign_keys = ON;",
            schedule.id
        ))
        .await;
    let mut process = runtime.subscribe(ReadFrom::Now);

    within(runtime.schedules().cancel(&schedule.id, None))
        .await
        .expect("canceled");

    assert_eq!(
        store
            .schedule_store()
            .schedule_session(&schedule.id)
            .await
            .expect("read"),
        None
    );
    assert!(process.next().now_or_never().is_none(), "nothing is told");
}

/// A prefix that begins no schedule, or several, or another session's within this one, is refused
/// by what it is.
#[tokio::test(start_paused = true)]
async fn a_cancel_is_refused_for_a_prefix_that_begins_none_several_or_another_session_s() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = runtime(&install, &scripts).await;
    let id = stored(&install, &runtime).await;
    let other = stored(&install, &runtime).await;
    let store = runtime.store_for_test();
    let alike = |tail: &str| format!("abcdef01-0000-4000-8000-{tail}");
    let mine = hourly_as(&store, id, alike("000000000001")).await;
    let theirs = hourly_as(&store, other, alike("000000000002")).await;
    let door = runtime.schedules();

    assert!(matches!(
        within(door.cancel("ffffffff", None)).await,
        Err(MekaError::ScheduleNotFound { .. })
    ));
    match within(door.cancel("", None)).await {
        Err(MekaError::ScheduleNotFound { .. }) => {}
        other => panic!("a blank prefix names nothing: {other:?}"),
    }
    assert!(matches!(
        within(door.cancel(&theirs.id, Some(id))).await,
        Err(MekaError::ScheduleNotFound { .. })
    ));
    match within(door.cancel("abcdef01", None)).await {
        Err(error @ MekaError::AmbiguousScheduleId { .. }) => {
            let said = error.to_string();
            assert!(
                said.contains(&mine.id) && said.contains(&theirs.id),
                "{said}"
            );
        }
        other => panic!("refused as ambiguous: {other:?}"),
    }
    assert_eq!(
        within(door.cancel("abcdef01", Some(id)))
            .await
            .expect("one within the session")
            .id,
        mine.id
    );
    assert_eq!(
        store
            .schedule_store()
            .list_all_schedules()
            .await
            .expect("listed")
            .len(),
        1,
        "only the one named within its session was canceled"
    );
}

// What a listing shows.

/// A resident session's level is what it shows, not what its row says: a row written behind its
/// back at a level this installation does not enable leaves its schedule able to fire.
#[tokio::test(start_paused = true)]
async fn a_listing_reads_a_resident_session_s_level_from_the_session() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = runtime(&install, &scripts).await;
    let id = stored(&install, &runtime).await;
    let store = runtime.store_for_test();
    hourly(&store, id).await;
    let handle = runtime.session(id);
    within(handle.status()).await.expect("resident");
    recorded_at(&store, id, Permission::Unrestricted).await;

    let listed = within(runtime.schedules().list(Some(id)))
        .await
        .expect("listed");

    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].level, Some(Permission::Read));
    assert_eq!(listed[0].withheld, Withheld::No);
}

/// `show` answers the schedule a prefix begins, within its session or over every session's; one of
/// another session's within this one is not found, and a prefix that begins several is ambiguous.
#[tokio::test(start_paused = true)]
async fn show_answers_the_schedule_a_prefix_begins_within_its_session_or_over_all() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = runtime(&install, &scripts).await;
    let id = stored(&install, &runtime).await;
    let other = stored(&install, &runtime).await;
    let store = runtime.store_for_test();
    let alike = |head: &str| format!("{head}-0000-4000-8000-000000000001");
    let mine = hourly_as(&store, id, alike("abcdef01")).await;
    let theirs = hourly_as(&store, other, alike("abcdef02")).await;
    let door = runtime.schedules();

    let shown = within(door.show("abcdef0", Some(id))).await;
    assert_eq!(shown.expect("one within").schedule.id, mine.id);
    let shown = within(door.show("abcdef02", None)).await;
    assert_eq!(shown.expect("one over all").schedule.id, theirs.id);
    assert!(matches!(
        within(door.show("abcdef02", Some(id))).await,
        Err(MekaError::ScheduleNotFound { .. })
    ));
    assert!(matches!(
        within(door.show("abcdef0", None)).await,
        Err(MekaError::AmbiguousScheduleId { .. })
    ));
}

/// A dormant session's level is its row's as the fire door reads it: one this installation does
/// not enable is `none`, at which its schedule cannot fire.
#[tokio::test(start_paused = true)]
async fn a_listing_reads_a_dormant_session_s_level_as_the_fire_door_does() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = runtime(&install, &scripts).await;
    let id = stored(&install, &runtime).await;
    let store = runtime.store_for_test();
    hourly(&store, id).await;
    recorded_at(&store, id, Permission::Unrestricted).await;

    let listed = within(runtime.schedules().list(None))
        .await
        .expect("listed");

    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].level, Some(Permission::None));
    assert!(
        matches!(listed[0].withheld, Withheld::Yes(_)),
        "{:?}",
        listed[0].withheld
    );
}

/// A tool gate is judged against the tools this process can reach, so a listing says whether it
/// can fire rather than that it cannot tell.
#[tokio::test(start_paused = true)]
async fn a_listing_judges_a_tool_gate_against_the_process_s_tools() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = runtime(&install, &scripts).await;
    let id = stored(&install, &runtime).await;
    let door = runtime.schedules();
    let planted = within(door.create(NewSchedule {
        gate: gated(serde_json::json!({"tool": "file_read", "arguments": {"path": "x"}})),
        ..every_hour(id)
    }))
    .await
    .expect("created");

    let shown = within(door.show(planted.short_id(), Some(id)))
        .await
        .expect("shown");

    assert_eq!(shown.schedule.id, planted.id);
    assert_eq!(shown.withheld, Withheld::No);
}

// What a create refuses.

/// A schedule made where no sweep runs would never fire.
#[tokio::test(start_paused = true)]
async fn a_create_is_refused_where_scheduling_is_disabled() {
    let install = Install::with("\n[schedule]\nenabled = false\n");
    let scripts = Scripts::new();
    let runtime = runtime(&install, &scripts).await;
    let id = stored(&install, &runtime).await;
    assert!(matches!(
        within(runtime.schedules().create(every_hour(id))).await,
        Err(MekaError::SchedulingDisabled)
    ));
}

#[tokio::test(start_paused = true)]
async fn a_create_with_a_blank_prompt_is_refused() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = runtime(&install, &scripts).await;
    let id = stored(&install, &runtime).await;
    assert!(matches!(
        within(runtime.schedules().create(NewSchedule {
            prompt: "  ".to_string(),
            ..every_hour(id)
        }))
        .await,
        Err(MekaError::EmptyPrompt)
    ));
}

#[tokio::test(start_paused = true)]
async fn a_create_on_no_session_is_refused() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = runtime(&install, &scripts).await;
    let nobody = Uuid::new_v4();
    assert!(matches!(
        within(runtime.schedules().create(every_hour(nobody))).await,
        Err(MekaError::SessionNotFound(id)) if id == nobody
    ));
}

/// A schedule is a root session's: nothing outside its parent's call runs a sub-agent.
#[tokio::test(start_paused = true)]
async fn a_create_on_a_sub_agent_s_session_is_refused() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = runtime(&install, &scripts).await;
    let parent = stored(&install, &runtime).await;
    let store = runtime.store_for_test();
    let (child, _lock) = store
        .create_child_session_for_test(
            parent,
            Some(install.work()),
            Vec::new(),
            None,
            "read".to_string(),
            "test-profile".to_string(),
        )
        .await
        .expect("a sub-agent's session");
    match within(runtime.schedules().create(every_hour(child))).await {
        Err(MekaError::SessionNotDrivable(sentence)) => {
            assert!(sentence.contains(&parent.to_string()), "{sentence}");
        }
        other => panic!("refused as a sub-agent's: {other:?}"),
    }
}

/// A schedule is refused on a sub-agent's session whether or not its parent is in the store, and
/// the refusal names the sub-agent's own id: one whose parent is here names the parent to plant it
/// on, and one imported without its parent names none. A root session's is planted.
#[tokio::test(start_paused = true)]
async fn a_create_on_a_sub_agent_s_session_is_refused_naming_it_whether_or_not_its_parent_is_here()
{
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = runtime(&install, &scripts).await;
    let parent = stored(&install, &runtime).await;
    let store = runtime.store_for_test();
    let (child, _lock) = store
        .create_child_session_for_test(
            parent,
            Some(install.work()),
            Vec::new(),
            None,
            "read".to_string(),
            "test-profile".to_string(),
        )
        .await
        .expect("a sub-agent's session");
    // Spawn terms with no parent, as an import without its parent leaves them.
    let orphan = stored(&install, &runtime).await;
    store
        .run_sql_for_test(&format!(
            "UPDATE sessions SET subagent_spec_json = '{{}}' WHERE id = '{orphan}'"
        ))
        .await;

    for (whose, session, redirect) in [
        ("with its parent here", child, Some(parent)),
        ("imported without its parent", orphan, None),
    ] {
        let sentence = match within(runtime.schedules().create(every_hour(session))).await {
            Err(MekaError::SessionNotDrivable(sentence)) => sentence,
            other => panic!("a sub-agent's session {whose} is refused as one: {other:?}"),
        };
        assert!(
            sentence.contains(&session.to_string()),
            "the refusal names the sub-agent {whose}: {sentence}"
        );
        match redirect {
            Some(parent) => assert!(
                sentence.contains(&format!("create the schedule on '{parent}'")),
                "{sentence}"
            ),
            None => assert!(
                !sentence.contains("create the schedule on"),
                "with no parent in the store there is no session to plant it on: {sentence}"
            ),
        }
    }
    within(runtime.schedules().create(every_hour(parent)))
        .await
        .expect("planted on a root session");
}

/// At a level where no tool runs nothing a schedule fires could run.
#[tokio::test(start_paused = true)]
async fn a_create_on_a_session_at_which_no_tool_runs_is_refused() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = runtime(&install, &scripts).await;
    let id = stored(&install, &runtime).await;
    recorded_at(&runtime.store_for_test(), id, Permission::Unrestricted).await;
    assert!(matches!(
        within(runtime.schedules().create(every_hour(id))).await,
        Err(MekaError::UnattendedWorkRefused { level }) if level == Permission::None.to_string()
    ));
}

/// A resident session's level is what it shows, not what its row says: a create there is refused
/// for unattended work at the level it shows, or planted with its gate at it, whatever the row
/// says.
#[tokio::test(start_paused = true)]
async fn a_create_reads_a_resident_session_s_level_from_the_session() {
    let install = Install::configured(
        &crate::process::tests::CONFIG
            .replace("enabled = [\"read\"", "enabled = [\"none\", \"read\""),
    );
    let scripts = Scripts::new();
    let runtime = runtime(&install, &scripts).await;
    let store = runtime.store_for_test();
    let at_read = stored(&install, &runtime).await;
    let at_none = stored(&install, &runtime).await;
    for id in [at_read, at_none] {
        within(runtime.session(id).status())
            .await
            .expect("resident");
    }
    within(
        runtime
            .catalog()
            .set(at_none, SettingChange::Level(Permission::None)),
    )
    .await
    .expect("set");
    recorded_at(&store, at_read, Permission::Unrestricted).await;
    recorded_at(&store, at_none, Permission::Read).await;
    let door = runtime.schedules();

    assert!(matches!(
        within(door.create(every_hour(at_none))).await,
        Err(MekaError::UnattendedWorkRefused { level }) if level == Permission::None.to_string()
    ));
    let planted = within(door.create(NewSchedule {
        gate: gated(serde_json::json!({"tool": "file_read", "arguments": {"path": "x"}})),
        ..every_hour(at_read)
    }))
    .await
    .expect("planted");
    assert_eq!(
        planted.gate.map(|gate| gate.permission),
        Some(Permission::Read)
    );
}

/// A gate the level does not let run is the session's to raise; one whose tool cannot be a gate is
/// a request to change; one that may run is planted with the level that authorized it.
#[tokio::test(start_paused = true)]
async fn a_create_s_gate_is_refused_by_what_would_lift_it_and_planted_with_its_level() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = runtime(&install, &scripts).await;
    let id = stored(&install, &runtime).await;
    let door = runtime.schedules();

    match within(door.create(NewSchedule {
        gate: gated(serde_json::json!({"command": "true"})),
        ..every_hour(id)
    }))
    .await
    {
        Err(error @ MekaError::GateNotAuthorized { .. }) => {
            assert_eq!(error.kind(), meka_base::error::ErrorKind::SessionPermission)
        }
        other => panic!("a shell gate at `read` is refused: {other:?}"),
    }
    match within(door.create(NewSchedule {
        gate: gated(serde_json::json!({"tool": "no_such_tool", "arguments": {}})),
        ..every_hour(id)
    }))
    .await
    {
        Err(error @ MekaError::GateNotAuthorized { .. }) => {
            assert_eq!(error.kind(), meka_base::error::ErrorKind::InvalidBody);
        }
        other => panic!("a gate on no tool is refused: {other:?}"),
    }
    let planted = within(door.create(NewSchedule {
        gate: gated(serde_json::json!({"tool": "file_read", "arguments": {"path": "x"}})),
        ..every_hour(id)
    }))
    .await
    .expect("planted");
    assert_eq!(
        planted.gate.map(|gate| gate.permission),
        Some(Permission::Read)
    );
}

/// A gate on a tool whose MCP server has yet to connect says so, flag and sentence; one on a tool
/// of a server there is none of says neither.
#[tokio::test(start_paused = true)]
async fn a_create_s_gate_on_a_tool_whose_server_is_still_connecting_says_so() {
    // A server that takes the connection and never answers, so its first connect stays pending.
    let silent = std::net::TcpListener::bind("127.0.0.1:0").expect("a port");
    let install = Install::with(&format!(
        "\n[mcp]\nconnect_timeout = \"100000h\"\n[[mcp.servers]]\nname = \"slow\"\ntransport = \
         \"http\"\nurl = \"http://{}/mcp\"\n",
        silent.local_addr().expect("its address")
    ));
    let scripts = Scripts::new();
    let runtime = runtime(&install, &scripts).await;
    let id = stored(&install, &runtime).await;
    let door = runtime.schedules();
    let on = |tool: &str| NewSchedule {
        gate: gated(serde_json::json!({"tool": tool, "arguments": {}})),
        ..every_hour(id)
    };

    match within(door.create(on("mcp__slow__probe"))).await {
        Err(
            error @ MekaError::GateNotAuthorized {
                still_connecting: true,
                ..
            },
        ) => assert!(
            error
                .to_string()
                .ends_with("; its MCP server has not finished connecting"),
            "{error}"
        ),
        other => panic!("refused as still connecting: {other:?}"),
    }
    match within(door.create(on("mcp__none__probe"))).await {
        Err(
            error @ MekaError::GateNotAuthorized {
                still_connecting: false,
                ..
            },
        ) => assert!(!error.to_string().contains("connecting"), "{error}"),
        other => panic!("refused as a tool there is none of: {other:?}"),
    }
}

#[tokio::test(start_paused = true)]
async fn a_create_whose_time_has_no_next_occurrence_is_refused() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = runtime(&install, &scripts).await;
    let id = stored(&install, &runtime).await;
    let past = runtime.store_for_test().clock().now() - chrono::Duration::hours(1);
    assert!(matches!(
        within(runtime.schedules().create(NewSchedule {
            timing: Timing::At(past),
            ..every_hour(id)
        }))
        .await,
        Err(MekaError::Usage(_))
    ));
}

#[tokio::test(start_paused = true)]
async fn a_create_past_the_session_s_limit_is_refused() {
    let install = Install::with("\n[schedule]\nmax_schedules = 1\n");
    let scripts = Scripts::new();
    let runtime = runtime(&install, &scripts).await;
    let id = stored(&install, &runtime).await;
    let door = runtime.schedules();
    within(door.create(every_hour(id)))
        .await
        .expect("the first fits");
    assert!(matches!(
        within(door.create(every_hour(id))).await,
        Err(MekaError::ScheduleLimitReached { existing: 1 })
    ));
}
