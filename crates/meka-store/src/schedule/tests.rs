use chrono::Utc;

use super::*;

/// A row this build cannot decode is still a schedule somebody can cancel: resolved over the
/// raw ids, since every listing skips it, and left uncancelable it warns on every poll and
/// keeps its session out of retention for good.
#[tokio::test]
async fn an_unreadable_schedule_can_still_be_canceled_by_id() {
    let store = Store::for_test().await;
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create");
    let id = Uuid::new_v4().to_string();
    let row_id = id.clone();
    let session = session_id.to_string();
    store
        .connection
        .call(move |connection| -> rusqlite::Result<()> {
            connection.execute(
                "INSERT INTO schedules (id, session_id, kind, spec, prompt, created_at, \
                     next_fire_at) VALUES (?1, ?2, 'bogus', 'nothing this build reads', 'p', ?3, ?3)",
                rusqlite::params![row_id, session, chrono::Utc::now().to_rfc3339()],
            )?;
            Ok(())
        })
        .await
        .expect("a row no build decodes");
    assert!(
        store
            .schedule_store()
            .list_schedules(session_id)
            .await
            .expect("list")
            .is_empty(),
        "the listing skips it"
    );
    let canceled = store
        .schedule_store()
        .cancel_schedule(session_id, &id[..8])
        .await
        .expect("cancel resolves by raw id");
    assert_eq!(
        canceled.map(|canceled| canceled.id).as_deref(),
        Some(id.as_str())
    );
    let left: i64 = store
        .connection
        .call(move |connection| {
            connection.query_row(
                "SELECT count(*) FROM schedules WHERE id = ?1",
                [id],
                |row| row.get(0),
            )
        })
        .await
        .expect("count");
    assert_eq!(left, 0, "the row is gone");
}

/// A row that names its session, or a fire that names itself, by something that is no id is
/// still canceled, and the fire withdrawn: canceling is the remedy for a damaged row, and only
/// what would announce it is left out.
#[tokio::test]
async fn a_schedule_whose_ids_do_not_parse_can_still_be_canceled() {
    let store = Store::for_test().await;
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create");
    let id = Uuid::new_v4().to_string();
    let row_id = id.clone();
    let session = session_id.to_string();
    store
        .connection
        .call(move |connection| -> rusqlite::Result<()> {
            let now = chrono::Utc::now().to_rfc3339();
            // A hand edit the foreign key would refuse.
            connection.execute_batch("PRAGMA foreign_keys = OFF")?;
            connection.execute(
                "INSERT INTO schedules (id, session_id, kind, spec, prompt, created_at, \
                     next_fire_at) VALUES (?1, 'not-a-session-id', 'every', '1h', 'p', ?2, ?2)",
                rusqlite::params![row_id, now],
            )?;
            connection.execute_batch("PRAGMA foreign_keys = ON")?;
            connection.execute(
                "INSERT INTO inbox_items (id, session_id, class, source, body, created_at, \
                     schedule_id, occurrences, due_at, fired_at) \
                     VALUES ('not-an-item-id', ?1, 'steer', '', 'p', ?2, ?3, 1, ?2, ?2)",
                rusqlite::params![session, now, row_id],
            )?;
            Ok(())
        })
        .await
        .expect("rows no build writes");

    assert_eq!(
        store
            .schedule_store()
            .delete_schedule(&id)
            .await
            .expect("the cancel commits"),
        Some(CanceledSchedule {
            id: id.clone(),
            session_id: None,
            withdrawn: Vec::new(),
        })
    );
    let (left, failure) = store
        .connection
        .call(
            move |connection| -> rusqlite::Result<(i64, Option<String>)> {
                Ok((
                    connection.query_row(
                        "SELECT count(*) FROM schedules WHERE id = ?1",
                        [id],
                        |row| row.get(0),
                    )?,
                    connection.query_row(
                        "SELECT failure FROM inbox_items WHERE id = 'not-an-item-id'",
                        [],
                        |row| row.get(0),
                    )?,
                ))
            },
        )
        .await
        .expect("read back");
    assert_eq!(
        (left, failure.as_deref()),
        (0, Some("its schedule was canceled")),
        "the row is gone and its fire withdrawn"
    );
}

async fn schedule_fixture(
    store: &Store,
    session_id: Uuid,
    timing: meka_base::schedule::Timing,
    gate: Option<meka_base::schedule::Gate>,
) -> meka_base::schedule::Schedule {
    let created_at = chrono::Utc::now();
    let next_fire_at = timing.next_after(created_at).expect("has a next fire");
    let schedule = meka_base::schedule::Schedule {
        attempts: 0,
        id: Uuid::new_v4().to_string(),
        session_id,
        timing,
        prompt: "check the deploy".to_string(),
        gate,
        created_at,
        last_fired_at: None,
        next_fire_at,
    };
    store
        .schedule_store()
        .create_schedule(&schedule, usize::MAX)
        .await
        .expect("create schedule");
    schedule
}

/// The cap is held in the transaction that writes the row, so no door's count-then-insert can
/// let a race past it, and a refusal writes nothing.
#[tokio::test]
async fn the_schedule_cap_is_enforced_where_the_row_is_written() {
    let store = Store::for_test().await;
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create session");
    let schedule = |prompt: &str| {
        let now = chrono::Utc::now();
        meka_base::schedule::Schedule {
            attempts: 0,
            id: Uuid::new_v4().to_string(),
            session_id,
            timing: meka_base::schedule::Timing::parse_every("1h").expect("parses"),
            prompt: prompt.to_string(),
            gate: None,
            created_at: now,
            last_fired_at: None,
            next_fire_at: now + chrono::Duration::hours(1),
        }
    };
    let schedule_store = store.schedule_store();
    assert_eq!(
        schedule_store
            .create_schedule(&schedule("first"), 1)
            .await
            .expect("first"),
        ScheduleCreation::Created
    );
    assert_eq!(
        schedule_store
            .create_schedule(&schedule("second"), 1)
            .await
            .expect("second"),
        ScheduleCreation::AtCapacity { existing: 1 }
    );
    assert_eq!(
        schedule_store
            .list_schedules(session_id)
            .await
            .expect("list")
            .len(),
        1,
        "nothing is written past the cap"
    );
    assert_eq!(
        schedule_store
            .create_schedule(&schedule("third"), usize::MAX)
            .await
            .expect("third"),
        ScheduleCreation::Created
    );
}

#[tokio::test]
async fn schedule_round_trips_through_the_database() {
    let store = Store::for_test().await;
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create session");
    let written = schedule_fixture(
        &store,
        session_id,
        meka_base::schedule::Timing::parse_every("30m").expect("parses"),
        Some(meka_base::schedule::Gate {
            probe: meka_base::schedule::GateProbe::Shell {
                command: "gh pr checks 123".to_string(),
            },
            predicate: meka_base::schedule::GatePredicate::Changed,
            last_output: None,
            permission: meka_base::permission::Permission::Unrestricted,
        }),
    )
    .await;

    let schedules = store
        .schedule_store()
        .list_schedules(session_id)
        .await
        .expect("list schedules");
    assert_eq!(schedules.len(), 1);
    let read = &schedules[0];
    assert_eq!(read.id, written.id);
    assert_eq!(read.prompt, "check the deploy");
    assert_eq!(read.timing.spec(), written.timing.spec());
    let gate = read.gate.as_ref().expect("gate survived the round trip");
    assert_eq!(gate.probe, meka_base::schedule::GateProbe::Shell {
        command: "gh pr checks 123".to_string(),
    });
    assert_eq!(gate.predicate, meka_base::schedule::GatePredicate::Changed);
}

/// Schedules are keyed to the conversation that asked for them, so deleting the session must
/// not leave a scheduler entry that fires into nothing.
#[tokio::test]
async fn deleting_a_session_cascades_to_its_schedules() {
    let store = Store::for_test().await;
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create session");
    schedule_fixture(
        &store,
        session_id,
        meka_base::schedule::Timing::parse_every("30m").expect("parses"),
        None,
    )
    .await;

    store
        .delete_session(session_id)
        .await
        .expect("delete session");

    let due = store
        .schedule_store()
        .list_due_schedules(chrono::Utc::now() + chrono::Duration::days(365))
        .await
        .expect("list due");
    assert!(due.is_empty(), "the schedule should have cascaded away");
}

/// `meka schedule list` and `cancel` work from a schedule id, so they need every schedule
/// regardless of when it is due. Approximating it with "due within the next century" leaves a
/// schedule due past that horizon invisible and therefore uncancelable.
#[tokio::test]
async fn list_all_includes_schedules_beyond_any_due_horizon() {
    let store = Store::for_test().await;
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create session");
    let far_future = chrono::Utc::now() + chrono::Duration::days(365 * 200);
    schedule_fixture(
        &store,
        session_id,
        meka_base::schedule::Timing::At(far_future),
        None,
    )
    .await;

    assert!(
        store
            .schedule_store()
            .list_due_schedules(chrono::Utc::now() + chrono::Duration::days(365 * 100))
            .await
            .expect("list due")
            .is_empty(),
        "fixture must actually sit beyond the horizon the old query used"
    );
    assert_eq!(
        store
            .schedule_store()
            .list_all_schedules()
            .await
            .expect("list all")
            .len(),
        1
    );
}

#[tokio::test]
async fn list_due_selects_only_schedules_whose_time_has_come() {
    let store = Store::for_test().await;
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create session");
    schedule_fixture(
        &store,
        session_id,
        meka_base::schedule::Timing::parse_every("1h").expect("parses"),
        None,
    )
    .await;

    let none_yet = store
        .schedule_store()
        .list_due_schedules(chrono::Utc::now())
        .await
        .expect("list due");
    assert!(none_yet.is_empty(), "not due for another hour");

    let later = store
        .schedule_store()
        .list_due_schedules(chrono::Utc::now() + chrono::Duration::hours(2))
        .await
        .expect("list due");
    assert_eq!(later.len(), 1);
}

/// The anchoring rule at the storage layer: claiming an occurrence records when the schedule is
/// next due and stamping the fire records when it fired, and a subsequent read reconstructs the
/// same anchor the in-memory scheduler held. Without the `last_fired_at` half, a restart would
/// re-anchor on `created_at` and replay every occurrence since.
#[tokio::test]
async fn stamping_a_fire_persists_the_anchor_for_the_next_process() {
    let store = Store::for_test().await;
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create session");
    let schedule = schedule_fixture(
        &store,
        session_id,
        meka_base::schedule::Timing::parse_every("1h").expect("parses"),
        None,
    )
    .await;

    let fired_at = chrono::Utc::now();
    let next = schedule
        .timing
        .next_after(fired_at)
        .expect("has a next fire");
    assert!(
        store
            .schedule_store()
            .claim_occurrence(
                &schedule.id,
                schedule.next_fire_at,
                "this-process",
                fired_at,
                fired_at + chrono::Duration::hours(1),
            )
            .await
            .expect("claim the occurrence"),
        "the occurrence is unclaimed, so this process takes it"
    );
    store
        .schedule_store()
        .queue_fire(
            &schedule,
            "this-process",
            Some(next),
            None,
            fire_of(&schedule, fired_at),
        )
        .await
        .expect("record the fire");

    let reloaded = store
        .schedule_store()
        .list_schedules(session_id)
        .await
        .expect("list schedules");
    let reloaded = reloaded.first().expect("schedule still present");
    assert!(reloaded.last_fired_at.is_some());
    assert_eq!(
        reloaded.anchor(),
        reloaded.last_fired_at.unwrap_or_default()
    );
    // One hour on from the fire, not from creation.
    assert_eq!(
        (reloaded.next_fire_at - fired_at).num_seconds(),
        chrono::Duration::hours(1).num_seconds()
    );
}

/// A host on its way out gives back the lease of a schedule whose gate its stopped sweep was
/// running, and takes back the attempt that claim counted, so the occurrence is anyone's again
/// at once. A lease its sweep left to run out stays, and so does another host's.
#[tokio::test]
async fn giving_back_releases_the_gate_a_stopped_sweep_was_running_and_no_other_claim() {
    let store = Store::for_test().await;
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create session");
    let every_hour = || meka_base::schedule::Timing::parse_every("1h").expect("parses");
    let cut_short = schedule_fixture(&store, session_id, every_hour(), None).await;
    let left_to_run_out = schedule_fixture(&store, session_id, every_hour(), None).await;
    let theirs = schedule_fixture(&store, session_id, every_hour(), None).await;
    let owner = store.scheduler_memory().owner().to_string();
    let now = chrono::Utc::now();
    for (schedule, host) in [
        (&cut_short, owner.as_str()),
        (&left_to_run_out, owner.as_str()),
        (&theirs, "host-b"),
    ] {
        assert!(
            store
                .schedule_store()
                .claim_occurrence(
                    &schedule.id,
                    schedule.next_fire_at,
                    host,
                    now,
                    now + chrono::Duration::hours(1),
                )
                .await
                .expect("claim"),
            "the occurrence is takeable"
        );
    }

    // What a sweep stopped inside the first one's gate leaves behind. The second one's gate
    // returned, and its lease was left on purpose.
    let memory = store.scheduler_memory();
    memory.gate_started(&cut_short.id);
    memory.gate_started(&left_to_run_out.id);
    memory.gate_ended(&left_to_run_out.id);

    store
        .schedule_store()
        .give_back_gates_cut_short()
        .await
        .expect("give back");
    let claim = async |id: &str| {
        let id = id.to_string();
        store
            .connection
            .call(
                move |connection| -> rusqlite::Result<(Option<String>, Option<String>, i64)> {
                    connection.query_row(
                        "SELECT claimed_by, claim_expires_at, attempts FROM schedules \
                             WHERE id = ?1",
                        [id],
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                    )
                },
            )
            .await
            .expect("the row")
    };
    assert_eq!(claim(&cut_short.id).await, (None, None, 0));
    for (schedule, host) in [(&left_to_run_out, owner.as_str()), (&theirs, "host-b")] {
        let (holder, expires, attempts) = claim(&schedule.id).await;
        assert_eq!(
            (holder.as_deref(), expires.is_some(), attempts),
            (Some(host), true, 1),
            "a claim no stopped gate held stays as it was"
        );
    }
}

/// The fire a sweep queues for `schedule`'s occurrence, fired at `fired_at`.
fn fire_of(
    schedule: &meka_base::schedule::Schedule,
    fired_at: chrono::DateTime<chrono::Utc>,
) -> meka_base::inbox::Fire {
    meka_base::inbox::Fire {
        schedule_id: schedule.id.clone(),
        gate_output: None,
        occurrences: 1,
        due_at: schedule.next_fire_at,
        fired_at,
    }
}

/// Claim `schedule`'s occurrence for `owner` and queue `fire` as spending it, moving the
/// schedule on an hour, as a sweep that fired it does.
async fn fire(
    store: &Store,
    schedule: &meka_base::schedule::Schedule,
    owner: &str,
    fire: meka_base::inbox::Fire,
) -> ClaimClosed<crate::inbox::QueuedFire> {
    let now = chrono::Utc::now();
    assert!(
        store
            .schedule_store()
            .claim_occurrence(
                &schedule.id,
                schedule.next_fire_at,
                owner,
                now,
                now + chrono::Duration::hours(1),
            )
            .await
            .expect("claim"),
        "the occurrence is takeable"
    );
    store
        .schedule_store()
        .queue_fire(
            schedule,
            owner,
            Some(schedule.next_fire_at + chrono::Duration::hours(1)),
            Some("baseline"),
            fire,
        )
        .await
        .expect("queue the fire")
}

/// A fire is queued with its facts, as a `steer` of the schedule's words, by the write that
/// spends its occurrence: the schedule moves on, records when it fired and what its gate saw,
/// and gives its claim up.
#[tokio::test]
async fn a_fire_is_queued_with_its_facts_as_its_occurrence_is_spent() {
    let store = Store::for_test().await;
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create session");
    let schedule = schedule_fixture(
        &store,
        session_id,
        meka_base::schedule::Timing::parse_every("1h").expect("parses"),
        Some(meka_base::schedule::Gate {
            probe: meka_base::schedule::GateProbe::Shell {
                command: "gh pr checks 123".to_string(),
            },
            predicate: meka_base::schedule::GatePredicate::Changed,
            last_output: None,
            permission: meka_base::permission::Permission::Unrestricted,
        }),
    )
    .await;
    let fired_at = schedule.next_fire_at + chrono::Duration::seconds(5);
    let mut facts = fire_of(&schedule, fired_at);
    facts.gate_output = Some("state: failed".to_string());
    facts.occurrences = 3;

    let ClaimClosed::Yes(queued) = fire(&store, &schedule, "host-a", facts.clone()).await else {
        panic!("the claim closes");
    };
    assert_eq!((queued.replaces, queued.occurrences), (None, 3));
    let item = store
        .inbox_store()
        .get(queued.item_id)
        .await
        .expect("get")
        .expect("the fire is in the inbox");
    assert_eq!(item.origin, meka_base::inbox::InboxOrigin::Fire(facts));
    assert_eq!(
        (item.session_id, item.class, item.body.as_str()),
        (
            session_id,
            meka_base::conversation::InboxClass::Steer,
            "check the deploy"
        )
    );
    assert_eq!(item.state(), meka_base::inbox::InboxState::Pending);

    let after = store
        .schedule_store()
        .list_schedules(session_id)
        .await
        .expect("list")
        .into_iter()
        .next()
        .expect("a recurring schedule lives on");
    assert_eq!(
        after.next_fire_at,
        schedule.next_fire_at + chrono::Duration::hours(1)
    );
    assert_eq!(after.last_fired_at, Some(fired_at));
    assert_eq!(
        after
            .gate
            .as_ref()
            .and_then(|gate| gate.last_output.as_deref()),
        Some("baseline"),
        "and what its gate saw"
    );
    assert_eq!(after.attempts, 0, "and its claim is given up");
}

/// The two halves of a fire commit together: a fire the store refuses to queue leaves the
/// occurrence unspent, claimed and due again once the lease runs out, rather than spent with
/// nothing in the inbox to show for it.
#[tokio::test]
async fn a_fire_the_inbox_refuses_spends_no_occurrence() {
    let store = Store::for_test().await;
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create session");
    let schedule = schedule_fixture(
        &store,
        session_id,
        meka_base::schedule::Timing::parse_every("1h").expect("parses"),
        None,
    )
    .await;
    store
        .connection
        .call(|connection| {
            connection.execute_batch(
                "CREATE TEMP TRIGGER refuse_fires BEFORE INSERT ON inbox_items \
                     BEGIN SELECT RAISE(ABORT, 'refused'); END;",
            )
        })
        .await
        .expect("refuse every item");
    let now = chrono::Utc::now();
    assert!(
        store
            .schedule_store()
            .claim_occurrence(
                &schedule.id,
                schedule.next_fire_at,
                "host-a",
                now,
                now + chrono::Duration::hours(1),
            )
            .await
            .expect("claim")
    );
    store
        .schedule_store()
        .queue_fire(
            &schedule,
            "host-a",
            Some(schedule.next_fire_at + chrono::Duration::hours(1)),
            Some("baseline"),
            fire_of(&schedule, now),
        )
        .await
        .expect_err("the inbox refuses the fire");

    let after = store
        .schedule_store()
        .list_all_schedules()
        .await
        .expect("list")
        .into_iter()
        .next()
        .expect("the schedule is there");
    assert_eq!(
        (after.next_fire_at, after.last_fired_at, after.attempts),
        (schedule.next_fire_at, None, 1),
        "the occurrence is not spent, and the claim stands to expire"
    );
}

/// An occurrence that fires while its schedule's last fire waits joins it, under a new id: the
/// count grows, and the gate's output and when it fired are the new fire's, while the item
/// keeps its age, when its first occurrence was due and its retry state.
#[tokio::test]
async fn a_second_occurrence_joins_the_waiting_fire_under_a_new_id() {
    let store = Store::for_test().await;
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create session");
    let schedule = schedule_fixture(
        &store,
        session_id,
        meka_base::schedule::Timing::parse_every("1h").expect("parses"),
        None,
    )
    .await;
    let first_fired = schedule.next_fire_at;
    let mut first = fire_of(&schedule, first_fired);
    first.gate_output = Some("one".to_string());
    let ClaimClosed::Yes(waiting) = fire(&store, &schedule, "host-a", first).await else {
        panic!("the first fire is queued");
    };
    let not_before = chrono::Utc::now() + chrono::Duration::minutes(5);
    store
        .inbox_store()
        .defer_pending_for_test(&[waiting.item_id], not_before, Some("{\"title\":\"down\"}"))
        .await
        .expect("the first fire's turn failed and it waits");
    let before = store
        .inbox_store()
        .get(waiting.item_id)
        .await
        .expect("get")
        .expect("the waiting fire");

    let advanced = store
        .schedule_store()
        .list_schedules(session_id)
        .await
        .expect("list")
        .into_iter()
        .next()
        .expect("the schedule");
    let second_fired = advanced.next_fire_at;
    let mut second = fire_of(&advanced, second_fired);
    second.gate_output = Some("two".to_string());
    second.occurrences = 2;
    let ClaimClosed::Yes(joined) = fire(&store, &advanced, "host-a", second).await else {
        panic!("the second fire is queued");
    };

    assert_ne!(
        joined.item_id, waiting.item_id,
        "the joined fire takes a new id"
    );
    assert_eq!(
        (joined.replaces, joined.occurrences),
        (Some(waiting.item_id), 3)
    );
    assert!(
        store
            .inbox_store()
            .get(waiting.item_id)
            .await
            .expect("get")
            .is_none(),
        "no item has the old id"
    );
    let after = store
        .inbox_store()
        .get(joined.item_id)
        .await
        .expect("get")
        .expect("the joined fire");
    assert_eq!(
        after.origin,
        meka_base::inbox::InboxOrigin::Fire(meka_base::inbox::Fire {
            schedule_id: schedule.id.clone(),
            gate_output: Some("two".to_string()),
            occurrences: 3,
            due_at: first_fired,
            fired_at: second_fired,
        })
    );
    assert_eq!(
        (
            after.created_at,
            after.attempts,
            after.not_before,
            after.last_error.clone()
        ),
        (
            before.created_at,
            1,
            before.not_before,
            Some("{\"title\":\"down\"}".to_string())
        ),
        "it keeps its age and its retry state"
    );
    assert_eq!(
        store
            .inbox_store()
            .list_open(session_id)
            .await
            .expect("list")
            .len(),
        1,
        "one waiting fire per schedule"
    );
}

/// A fire the conversation already holds is history, so the next occurrence is a fire of its
/// own rather than a change to one the model has read.
#[tokio::test]
async fn a_fire_already_in_the_conversation_is_not_joined() {
    let store = Store::for_test().await;
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create session");
    let schedule = schedule_fixture(
        &store,
        session_id,
        meka_base::schedule::Timing::parse_every("1h").expect("parses"),
        None,
    )
    .await;
    let ClaimClosed::Yes(read) = fire(
        &store,
        &schedule,
        "host-a",
        fire_of(&schedule, schedule.next_fire_at),
    )
    .await
    else {
        panic!("the first fire is queued");
    };
    store
        .save_event_marking_inbox(
            session_id,
            &meka_base::conversation::Event::Append(meka_base::conversation::Message::user_turn(
                "",
                "the fire",
                Vec::new(),
            )),
            &[read.item_id],
            None,
        )
        .await
        .expect("a turn reads it");

    let advanced = store
        .schedule_store()
        .list_schedules(session_id)
        .await
        .expect("list")
        .into_iter()
        .next()
        .expect("the schedule");
    let ClaimClosed::Yes(next) = fire(
        &store,
        &advanced,
        "host-a",
        fire_of(&advanced, advanced.next_fire_at),
    )
    .await
    else {
        panic!("the second fire is queued");
    };
    assert_eq!((next.replaces, next.occurrences), (None, 1));
    assert_ne!(next.item_id, read.item_id);
    let earlier = store
        .inbox_store()
        .get(read.item_id)
        .await
        .expect("get")
        .expect("the fire the turn read");
    assert_eq!(earlier.state(), meka_base::inbox::InboxState::Appended);
    let meka_base::inbox::InboxOrigin::Fire(facts) = earlier.origin else {
        panic!("a fire");
    };
    assert_eq!(
        facts.occurrences, 1,
        "what the model read is left as it read it"
    );
}

/// Fire the next occurrence of the session's one schedule, as a sweep does. None joins another
/// when each is appended before the next.
async fn fire_next(store: &Store, session_id: Uuid) -> crate::inbox::QueuedFire {
    let current = store
        .schedule_store()
        .list_schedules(session_id)
        .await
        .expect("list")
        .into_iter()
        .next()
        .expect("the schedule");
    let ClaimClosed::Yes(queued) = fire(
        store,
        &current,
        "host-a",
        fire_of(&current, current.next_fire_at),
    )
    .await
    else {
        panic!("the fire is queued");
    };
    queued
}

/// Put `item_id` in the conversation, as a turn that read it does.
async fn append_fire(store: &Store, session_id: Uuid, item_id: Uuid) {
    store
        .save_event_marking_inbox(
            session_id,
            &meka_base::conversation::Event::Append(meka_base::conversation::Message::user_turn(
                "",
                "the fire",
                Vec::new(),
            )),
            &[item_id],
            None,
        )
        .await
        .expect("a turn appends it");
}

/// Canceling a schedule withdraws every fire the model has not read, saying why: the one
/// waiting, and the one a turn has appended that no provider has accepted yet, which the
/// turn failing would otherwise offer again. The one a provider accepted is history and stays.
#[tokio::test]
async fn canceling_a_schedule_withdraws_its_waiting_fire_and_leaves_one_already_read() {
    let store = Store::for_test().await;
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create session");
    let schedule = schedule_fixture(
        &store,
        session_id,
        meka_base::schedule::Timing::parse_every("1h").expect("parses"),
        None,
    )
    .await;
    let read = fire_next(&store, session_id).await;
    append_fire(&store, session_id, read.item_id).await;
    store
        .inbox_store()
        .mark_delivered(session_id)
        .await
        .expect("a provider accepts it");
    let appended = fire_next(&store, session_id).await;
    append_fire(&store, session_id, appended.item_id).await;
    let waiting = fire_next(&store, session_id).await;

    let canceled = store
        .schedule_store()
        .delete_schedule(&schedule.id)
        .await
        .expect("cancel")
        .expect("the schedule was there");
    assert_eq!(
        (canceled.id.as_str(), canceled.session_id),
        (schedule.id.as_str(), Some(session_id))
    );
    let mut withdrawn: Vec<Uuid> = canceled
        .withdrawn
        .iter()
        .map(|changed| changed.item.id)
        .collect();
    withdrawn.sort();
    let mut unread = vec![appended.item_id, waiting.item_id];
    unread.sort();
    assert_eq!(
        withdrawn, unread,
        "the cancel answers the fires it withdrew, and not the one the model read"
    );
    for item_id in unread {
        let item = store
            .inbox_store()
            .get(item_id)
            .await
            .expect("get")
            .expect("the fire");
        assert_eq!(
            (item.state(), item.failure.as_deref()),
            (
                meka_base::inbox::InboxState::Withdrawn,
                Some("its schedule was canceled")
            )
        );
    }
    assert_eq!(
        store
            .inbox_store()
            .get(read.item_id)
            .await
            .expect("get")
            .expect("the fire the model read")
            .state(),
        meka_base::inbox::InboxState::Delivered,
        "a fire the model read stays"
    );
}

/// A fire already in the conversation when its schedule is canceled cannot be unsaid. It is
/// withdrawn, so no failed turn or rewind offers it again; and when a provider accepts the
/// request that carries it all the same, the model has read it and the item says so beside the
/// withdrawal. One whose message left the log instead is in no request and is never delivered.
#[tokio::test]
async fn a_canceled_schedule_s_fire_in_an_accepted_request_is_delivered_all_the_same() {
    let store = Store::for_test().await;
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create session");
    let schedule = schedule_fixture(
        &store,
        session_id,
        meka_base::schedule::Timing::parse_every("1h").expect("parses"),
        None,
    )
    .await;
    let taken_back = fire_next(&store, session_id).await.item_id;
    append_fire(&store, session_id, taken_back).await;
    let accepted = fire_next(&store, session_id).await.item_id;
    append_fire(&store, session_id, accepted).await;
    store
        .schedule_store()
        .delete_schedule(&schedule.id)
        .await
        .expect("cancel")
        .expect("the schedule was there");
    let inbox = store.inbox_store();

    // The first one's turn ends with nothing from the model, and its opening leaves the log.
    inbox
        .reset_pending(&[taken_back], chrono::Utc::now())
        .await
        .expect("reset");
    assert_eq!(
        inbox
            .mark_delivered(session_id)
            .await
            .expect("deliver")
            .iter()
            .map(|delivered| delivered.item.id)
            .collect::<Vec<_>>(),
        [accepted],
        "a provider accepted the request the other one was in"
    );
    let read = inbox.get(accepted).await.expect("get").expect("the fire");
    assert_eq!(
        (read.state(), read.withdrawn_at.is_some()),
        (meka_base::inbox::InboxState::Delivered, true),
        "the model read it, and it is still one no reset offers again"
    );
    let gone = inbox.get(taken_back).await.expect("get").expect("the fire");
    assert_eq!(
        (gone.state(), gone.appended_at, gone.delivered_at),
        (meka_base::inbox::InboxState::Withdrawn, None, None),
        "its text is in no request"
    );
    assert!(
        inbox
            .take_pending(session_id, &[], chrono::Utc::now())
            .await
            .expect("pending")
            .is_empty(),
        "and neither is offered again"
    );
}

/// A rewind that takes the message of a fire withdrawn in the conversation takes the fire out
/// of the conversation with it, so no later request delivers what none carries.
#[tokio::test]
async fn a_rewind_takes_a_withdrawn_fire_out_of_the_conversation_with_its_message() {
    let store = Store::for_test().await;
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create session");
    let schedule = schedule_fixture(
        &store,
        session_id,
        meka_base::schedule::Timing::parse_every("1h").expect("parses"),
        None,
    )
    .await;
    let rewound = fire_next(&store, session_id).await.item_id;
    append_fire(&store, session_id, rewound).await;
    store
        .schedule_store()
        .delete_schedule(&schedule.id)
        .await
        .expect("cancel")
        .expect("the schedule was there");
    store
        .save_rewind(session_id, &meka_base::conversation::Event::Repair {
            replaced_count: 1,
            messages: Vec::new(),
        })
        .await
        .expect("rewind");

    let inbox = store.inbox_store();
    let gone = inbox.get(rewound).await.expect("get").expect("the fire");
    assert_eq!(
        (gone.state(), gone.appended_at),
        (meka_base::inbox::InboxState::Withdrawn, None)
    );
    assert!(
        inbox
            .mark_delivered(session_id)
            .await
            .expect("deliver")
            .is_empty(),
        "the next request carries nothing of it"
    );
    assert!(
        inbox
            .take_pending(session_id, &[], chrono::Utc::now())
            .await
            .expect("pending")
            .is_empty(),
        "and it is not offered again"
    );
}

/// The write that queues a fire notes it as told to nobody, for the one caller that takes the
/// note, with the id of the waiting fire it took the place of.
#[tokio::test]
async fn a_queued_fire_is_noted_untold_for_the_one_that_takes_its_note() {
    let store = Store::for_test().await;
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create session");
    let schedule = schedule_fixture(
        &store,
        session_id,
        meka_base::schedule::Timing::parse_every("1h").expect("parses"),
        None,
    )
    .await;
    let memory = store.scheduler_memory();
    let fired = fire_of(&schedule, schedule.next_fire_at);
    let ClaimClosed::Yes(first) = fire(&store, &schedule, "host-a", fired).await else {
        panic!("the claim closes");
    };
    let moved = store
        .schedule_store()
        .list_schedules(session_id)
        .await
        .expect("list schedules")
        .remove(0);
    let fired = fire_of(&moved, moved.next_fire_at);
    let ClaimClosed::Yes(joined) = fire(&store, &moved, "host-a", fired).await else {
        panic!("the claim closes");
    };
    assert_eq!(joined.replaces, Some(first.item_id), "it joined the first");

    let untold = |replaces| Some(meka_base::schedule::UntoldFire { replaces });
    assert_eq!(
        memory.take_untold_fire(joined.item_id),
        untold(Some(first.item_id))
    );
    assert_eq!(memory.take_untold_fire(joined.item_id), None, "taken once");
    assert_eq!(
        memory.take_untold_fire(first.item_id),
        untold(None),
        "noted by the write that queued it"
    );
}

/// A one-shot leaves the list when its fire is queued, and the fire is the delivery it was
/// spent on: nothing withdraws it.
#[tokio::test]
async fn a_one_shot_retired_by_its_fire_leaves_the_fire_to_be_delivered() {
    let store = Store::for_test().await;
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create session");
    let due_at = chrono::Utc::now() - chrono::Duration::minutes(1);
    let queued = store
        .schedule_store()
        .queue_fire_for_test(session_id, "stretch", meka_base::inbox::Fire {
            schedule_id: Uuid::new_v4().to_string(),
            gate_output: None,
            occurrences: 1,
            due_at,
            fired_at: chrono::Utc::now(),
        })
        .await
        .expect("queue the fire");
    assert!(
        store
            .schedule_store()
            .list_all_schedules()
            .await
            .expect("list")
            .is_empty(),
        "the one-shot is retired"
    );
    assert_eq!(
        store
            .inbox_store()
            .get(queued.item_id)
            .await
            .expect("get")
            .expect("its fire")
            .state(),
        meka_base::inbox::InboxState::Pending
    );
}

/// A cancel answers each fire it withdrew as it stood before the cancel and as the cancel left
/// it: one appended to a turn that no provider accepted, and one still waiting.
#[tokio::test]
async fn a_cancel_answers_each_fire_it_withdrew_as_it_was_and_as_it_left_it() {
    let store = Store::for_test().await;
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create session");
    let schedule = schedule_fixture(
        &store,
        session_id,
        meka_base::schedule::Timing::parse_every("1h").expect("parses"),
        None,
    )
    .await;
    let appended = fire_next(&store, session_id).await;
    append_fire(&store, session_id, appended.item_id).await;
    let waiting = fire_next(&store, session_id).await;

    let canceled = store
        .schedule_store()
        .delete_schedule(&schedule.id)
        .await
        .expect("cancel")
        .expect("the schedule was there");

    let mut told: Vec<(
        Uuid,
        Option<meka_base::inbox::InboxState>,
        meka_base::inbox::InboxState,
    )> = canceled
        .withdrawn
        .iter()
        .map(|changed| (changed.item.id, changed.was, changed.item.state()))
        .collect();
    told.sort_by_key(|(id, ..)| *id);
    let mut expected = vec![
        (
            appended.item_id,
            Some(meka_base::inbox::InboxState::Appended),
            meka_base::inbox::InboxState::Withdrawn,
        ),
        (
            waiting.item_id,
            Some(meka_base::inbox::InboxState::Pending),
            meka_base::inbox::InboxState::Withdrawn,
        ),
    ];
    expected.sort_by_key(|(id, ..)| *id);
    assert_eq!(told, expected);
}

/// A prefix resolves to the one schedule it begins, in a session's or in every session's; one that
/// begins several is refused naming two of them in full, and one that begins none names nothing.
#[tokio::test]
async fn a_prefix_resolves_to_one_schedule_or_is_refused_as_ambiguous_naming_two() {
    let store = Store::for_test().await;
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create session");
    let other = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create session");
    let mut ids = Vec::new();
    for (session, tail) in [
        (session_id, "000000000001"),
        (other, "000000000002"),
        (other, "000000000003"),
    ] {
        let mut schedule = schedule_fixture(
            &store,
            session,
            meka_base::schedule::Timing::parse_every("1h").expect("parses"),
            None,
        )
        .await;
        store
            .schedule_store()
            .delete_schedule(&schedule.id)
            .await
            .expect("cleared");
        schedule.id = format!("abcdef01-0000-4000-8000-{tail}");
        store
            .schedule_store()
            .create_schedule(&schedule, usize::MAX)
            .await
            .expect("created");
        ids.push(schedule.id);
    }
    let schedules = store.schedule_store();

    match schedules.resolve_schedule_id("abcdef01", None).await {
        Err(error @ MekaError::AmbiguousScheduleId { .. }) => {
            assert_eq!(
                error.to_string(),
                format!(
                    "ambiguous schedule id 'abcdef01' matches at least: {}, {}",
                    ids[0], ids[1]
                )
            );
            assert_eq!(error.kind(), meka_base::error::ErrorKind::InvalidBody);
        }
        other => panic!("refused as ambiguous: {other:?}"),
    }
    assert_eq!(
        schedules
            .resolve_schedule_id("abcdef01", Some(session_id))
            .await
            .expect("resolved"),
        Some(ids[0].clone())
    );
    assert_eq!(
        schedules
            .resolve_schedule_id("ffffffff", None)
            .await
            .expect("resolved"),
        None
    );
}

#[tokio::test]
async fn cancel_resolves_an_id_prefix_and_reports_ambiguity() {
    let store = Store::for_test().await;
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create session");
    let schedule = schedule_fixture(
        &store,
        session_id,
        meka_base::schedule::Timing::parse_every("30m").expect("parses"),
        None,
    )
    .await;

    assert!(
        store
            .schedule_store()
            .cancel_schedule(session_id, "nomatch")
            .await
            .expect("cancel runs")
            .is_none()
    );

    let canceled = store
        .schedule_store()
        .cancel_schedule(session_id, schedule.short_id())
        .await
        .expect("cancel runs")
        .expect("prefix matched");
    assert_eq!(canceled.id, schedule.id);
    assert!(
        store
            .schedule_store()
            .list_schedules(session_id)
            .await
            .expect("list schedules")
            .is_empty()
    );
}

/// A half-written gate is corruption, not "no gate": treating it as an ungated schedule would
/// silently promote a watcher into an unconditional timer that fires every interval.
#[tokio::test]
async fn a_row_with_a_half_written_gate_is_skipped_not_downgraded() {
    let store = Store::for_test().await;
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create session");
    let schedule = schedule_fixture(
        &store,
        session_id,
        meka_base::schedule::Timing::parse_every("30m").expect("parses"),
        Some(meka_base::schedule::Gate {
            probe: meka_base::schedule::GateProbe::Shell {
                command: "true".to_string(),
            },
            predicate: meka_base::schedule::GatePredicate::Succeeded,
            last_output: None,
            permission: meka_base::permission::Permission::Unrestricted,
        }),
    )
    .await;

    // Prove the row is readable before the corruption, so an empty result afterwards can only
    // be the decoder rejecting it.
    assert_eq!(
        store
            .schedule_store()
            .list_schedules(session_id)
            .await
            .expect("list schedules")
            .len(),
        1
    );

    let id = schedule.id.clone();
    store
        .connection
        .call(move |connection| -> rusqlite::Result<_> {
            connection.execute(
                "UPDATE schedules SET gate_spec_json = NULL WHERE id = ?1",
                rusqlite::params![id],
            )?;
            Ok(())
        })
        .await
        .expect("corrupt the row");

    assert!(
        store
            .schedule_store()
            .list_schedules(session_id)
            .await
            .expect("list schedules")
            .is_empty(),
        "the corrupt row is skipped rather than read as ungated"
    );
}

/// An unreadable `gate_permission` decodes to the level that authorizes nothing.
///
/// This is the arm a row holding a value this build does not resolve hits. It fails closed
/// (`Permission::None` authorizes no gate), and a fallback to `Unrestricted` would let every
/// such row silently regain unattended arbitrary shell. The fixtures all plant valid values, so
/// the one value that matters needs its own test.
#[test]
fn an_unreadable_gate_permission_authorizes_nothing() {
    let row = |permission: Option<&str>| ScheduleRow {
        attempts: 0,
        id: "7f3a1b2c-0000-0000-0000-000000000000".to_string(),
        session_id: uuid::Uuid::nil().to_string(),
        kind: "every".to_string(),
        spec: "1h".to_string(),
        prompt: "do the thing".to_string(),
        gate_kind: Some("shell".to_string()),
        gate_spec_json: Some(r#"{"shell":{"command":"true"},"when":"succeeded"}"#.to_string()),
        gate_last_output: None,
        gate_permission: permission.map(str::to_string),
        created_at: Utc::now().to_rfc3339(),
        last_fired_at: None,
        next_fire_at: Utc::now().to_rfc3339(),
        timezone: None,
    };

    // A value no build of Meka resolves.
    let unreadable = row(Some("elevated"))
        .decode()
        .expect("the row still decodes");
    let gate = unreadable
        .gate
        .expect("the gate survives; only its level is unreadable");
    assert_eq!(gate.permission, meka_base::permission::Permission::None);
    assert!(
        !gate.permission.allows_unattended_shell(),
        "an unreadable level must authorize no gate, or an upgrade re-arms every one of them"
    );

    // Absent is the same answer, for the same reason.
    let absent = row(None).decode().expect("decodes");
    assert_eq!(
        absent.gate.expect("gate").permission,
        meka_base::permission::Permission::None
    );

    // The control: a level Meka reads survives intact.
    let current = row(Some("unrestricted")).decode().expect("decodes");
    assert_eq!(
        current.gate.expect("gate").permission,
        meka_base::permission::Permission::Unrestricted
    );
}
