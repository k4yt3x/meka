//! The process stream: its own resumption, a session's tee, and what the runtime tells on it, on
//! sessions over a scripted provider and runtimes over a store file in a temporary directory, the
//! store's clock following tokio's paused one. Every test paces itself on an answer or an event,
//! and reads what the stream holds without waiting.

use std::{sync::Arc, time::Duration};

use chrono::{DateTime, Utc};
use futures::FutureExt;
use meka_agent::testing::{call, tool_round};
use meka_base::{
    conversation::InboxClass,
    error::{MekaError, Result},
    inbox::InboxState,
    permission::Permission,
    task::TaskStatus,
    turn::TurnStatus,
};
use meka_provider::mock::{MockEvent, text_round};
use meka_store::Store;

use super::*;
use crate::{
    event::{
        Answer, ApprovalAnswer, Asked, HistoryChange, MessageRef, OpenedOn, PartEvent, PartRef,
        ProfileFit, PromptId, PromptOutcome, Recorded, Row, RowPosition, SessionSettings,
        TurnOpening,
    },
    handle::{SettingChange, Undelivered},
    observer::Observer,
    process::{
        NewSession, OpenOptions, RuntimeSettings, WriteRow,
        tests::{
            Install, Scripts, idle_after_a_minute, item, lose_its_profile, run_a_turn, settings,
            stored, wait, within as answered,
        },
    },
    prompt::ClientAnswers,
    session::tests::{Setup, Unlimited, attach, next, until_ended, within},
};

fn start_of_the_tests() -> DateTime<Utc> {
    "2030-01-01T00:00:00Z".parse().expect("a time")
}

fn clock() -> Clock {
    Clock::following_tokio_for_test(start_of_the_tests())
}

/// What `subscription` holds now, without waiting.
fn held(subscription: &mut ProcessSubscription) -> Vec<Arc<ProcessEvent>> {
    let mut held = Vec::new();
    while let Some(Some(published)) = subscription.next().now_or_never() {
        held.push(published.event);
    }
    held
}

/// What `subscription` holds now, each event in the words [`said`] gives it.
fn told(subscription: &mut ProcessSubscription) -> Vec<String> {
    held(subscription).iter().map(|event| said(event)).collect()
}

/// An event in words a test compares: the kind, and what tells one of its kind from another.
fn said(event: &ProcessEvent) -> String {
    let row = |record: &SessionRecord| {
        record
            .row
            .as_ref()
            .map_or_else(|| "with no row".to_string(), |row| row.id.to_string())
    };
    match event {
        ProcessEvent::SessionCreated(record) => format!("created {}", row(record)),
        ProcessEvent::Session(record) => format!("session {}", row(record)),
        ProcessEvent::SessionDeleted { id } => format!("deleted {id}"),
        ProcessEvent::Resident {
            id, created: false, ..
        } => format!("resident {id}"),
        ProcessEvent::Resident {
            id, created: true, ..
        } => format!("resident {id}, created"),
        ProcessEvent::Released { id, .. } => format!("released {id}"),
        ProcessEvent::Turn {
            event: TurnEvent::Started(opening),
            ..
        } => format!("started {}", opening.turn_id),
        ProcessEvent::Turn {
            event: TurnEvent::Ended(closing),
            ..
        } => format!("ended {}", closing.turn_id),
        ProcessEvent::Prompt {
            event: PromptEvent::Opened(prompt),
            ..
        } => format!("prompt opened {:?}", prompt.id),
        ProcessEvent::Prompt {
            event: PromptEvent::Closed { id, .. },
            ..
        } => format!("prompt closed {id:?}"),
        ProcessEvent::Inbox { change, .. } => format!(
            "inbox {} {:?} {:?}",
            change.item.id,
            change.was,
            change.item.state()
        ),
        ProcessEvent::Task(task) => format!("task {} {:?}", task.id, task.status),
        ProcessEvent::Child { event } => format!("child {event:?}"),
        ProcessEvent::Gap { missed, .. } => format!("gap {missed:?}"),
    }
}

/// The words a session's own `event` is said in on the process stream, when it is shared.
fn shared(event: &Event) -> Option<String> {
    let session = Uuid::nil();
    let as_shared = match event {
        Event::Turn(event) => ProcessEvent::Turn {
            session,
            whose: Sharing::Root,
            event: event.clone(),
        },
        Event::Prompt(event) => ProcessEvent::Prompt {
            session,
            event: event.clone(),
        },
        Event::Inbox(change) => ProcessEvent::Inbox {
            session,
            whose: Sharing::Root,
            change: change.clone(),
        },
        Event::Task(task) => ProcessEvent::Task(task.clone()),
        Event::Child(event) => ProcessEvent::Child {
            event: event.clone(),
        },
        Event::Session(record) if record.row.is_some() => ProcessEvent::Session(record.clone()),
        _ => return None,
    };
    Some(said(&as_shared))
}

/// What a tee asks whether the process is leaving: a process that never leaves.
fn unlimited() -> Arc<dyn TurnSlots> {
    Arc::new(Unlimited)
}

/// The deletion of the session numbered `number`, as one event a test publishes by the dozen.
fn deleted(number: u128) -> ProcessEvent {
    ProcessEvent::SessionDeleted {
        id: Uuid::from_u128(number),
    }
}

/// [`deleted`]'s event in the words [`said`] gives it.
fn deleted_said(number: u128) -> String {
    format!("deleted {}", Uuid::from_u128(number))
}

// The stream.

/// A subscriber that comes back after an id is handed what followed it while the ring holds all of
/// it; once it does not, a `Gap` counting what it is not handed, and an uncounted one for an id
/// this stream never issued, each followed by everything the ring holds. One that comes back after
/// where the stream began misses nothing, and one that asks for everything held is handed the ring
/// and no gap.
#[tokio::test(start_paused = true)]
async fn a_subscriber_coming_back_past_the_ring_s_reach_is_told_its_gap_then_handed_the_ring() {
    let stream = ProcessStream::new(&clock(), 4);
    let began = stream.began_for_test();
    stream.publish(deleted(0));
    stream.publish(deleted(1));
    let mut again = stream.subscribe(ReadFrom::After(began));
    assert_eq!(told(&mut again), [deleted_said(0), deleted_said(1)]);

    for number in 2..7 {
        stream.publish(deleted(number));
    }
    let ring: Vec<String> = (3..7).map(deleted_said).collect();
    let mut behind = stream.subscribe(ReadFrom::After(began));
    assert_eq!(
        told(&mut behind),
        [vec!["gap Some(3)".to_string()], ring.clone()].concat()
    );
    let mut stranger = stream.subscribe(ReadFrom::After(crate::event::EventId(1)));
    assert_eq!(
        told(&mut stranger),
        [vec!["gap None".to_string()], ring.clone()].concat()
    );
    let mut joining = stream.subscribe(ReadFrom::Held);
    assert_eq!(told(&mut joining), ring);
    stream.publish(deleted(7));
    for subscription in [&mut behind, &mut stranger, &mut joining] {
        assert_eq!(told(subscription), [deleted_said(7)], "and goes on");
    }
}

/// A sub-agent's tee shares what its session publishes but its prompts, which are its root's.
#[tokio::test(start_paused = true)]
async fn a_sub_agent_s_tee_shares_no_prompt() {
    let stream = Arc::new(ProcessStream::new(&clock(), 16));
    let mut subscription = stream.subscribe(ReadFrom::Now);
    let id = Uuid::new_v4();
    let mut tee = Tee::new(&stream, Sharing::Child, unlimited(), Entering::Stored(id));
    tee.opened();
    tee.share(
        &Event::Prompt(PromptEvent::Closed {
            id: PromptId(Uuid::nil()),
            outcome: PromptOutcome::Expired,
            asked: Asked::Approval,
        }),
        None,
    );
    tee.share(&Event::Child(ChildEvent::Ended { child: id }), None);
    drop(tee);
    assert_eq!(told(&mut subscription), [
        format!("resident {id}"),
        format!("child Ended {{ child: {id} }}"),
        format!("released {id}"),
    ]);
}

/// A tee shares each event with the turn it was said in and whose session it is: a root's turn and
/// item as a root's, a sub-agent's as a sub-agent's; what the stream says of the session itself is
/// said in no turn.
#[tokio::test(start_paused = true)]
async fn a_tee_shares_the_turn_and_whose_session_it_is() {
    let stream = Arc::new(ProcessStream::new(&clock(), 64));
    let mut subscription = stream.subscribe(ReadFrom::Now);
    let turn = Uuid::new_v4();
    let started = Event::Turn(TurnEvent::Started(TurnOpening {
        turn_id: turn,
        source: meka_base::turn::TurnSource::Client,
        started_at: start_of_the_tests(),
        permission: Permission::Read,
        opened_on: OpenedOn::Nothing,
    }));
    let item = |session| meka_base::inbox::InboxItem {
        id: Uuid::new_v4(),
        session_id: session,
        class: InboxClass::Followup,
        origin: meka_base::inbox::InboxOrigin::Sent { source: None },
        body: "a word".to_string(),
        created_at: start_of_the_tests(),
        attempts: 0,
        not_before: None,
        last_error: None,
        appended_at: None,
        delivered_at: None,
        withdrawn_at: None,
        failure: None,
    };
    for sharing in [Sharing::Root, Sharing::Child] {
        let id = Uuid::new_v4();
        let mut tee = Tee::new(&stream, sharing, unlimited(), Entering::Stored(id));
        tee.opened();
        tee.share(&started, Some(turn));
        tee.share(
            &Event::Inbox(InboxChange::arrived(item(id), None)),
            Some(turn),
        );
        tee.share(&Event::Inbox(InboxChange::arrived(item(id), None)), None);
        drop(tee);
        let mut told = Vec::new();
        while let Some(Some(published)) = subscription.next().now_or_never() {
            told.push(match &*published.event {
                ProcessEvent::Turn { whose, .. } => (Some(*whose), published.turn),
                ProcessEvent::Inbox { whose, .. } => (Some(*whose), published.turn),
                _ => (None, published.turn),
            });
        }
        assert_eq!(told, [
            (None, None),
            (Some(sharing), Some(turn)),
            (Some(sharing), Some(turn)),
            (Some(sharing), None),
            (None, None),
        ]);
    }
}

/// A subscriber that misses nothing is never told a gap: what it has not read is held for it with
/// no bound, where one that may fall behind is told the gap and goes on from the newest.
#[tokio::test(start_paused = true)]
async fn a_subscriber_that_misses_nothing_is_handed_all_it_has_not_read() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let mut behind = runtime.subscribe(ReadFrom::Now);
    let mut whole = runtime.subscribe_missing_nothing(ReadFrom::Now);
    let published = 300;
    for number in 0..published {
        runtime.announce(deleted(number));
    }
    let all: Vec<String> = (0..published).map(deleted_said).collect();
    let deletions: Vec<String> = told(&mut whole)
        .into_iter()
        .filter(|said| said.starts_with("deleted") || said.starts_with("gap"))
        .collect();
    assert_eq!(deletions, all);
    let lagging = told(&mut behind);
    assert!(
        lagging
            .first()
            .is_some_and(|first| first.starts_with("gap")),
        "{lagging:?}"
    );
}

/// A subscription dropped is let go of at the next push, and at the next subscription when no
/// push came between: the stream holds no reader, and no detach, nobody reads.
#[tokio::test(start_paused = true)]
async fn a_dropped_subscription_is_let_go_of_at_the_next_push_or_subscription() {
    let stream = ProcessStream::new(&clock(), 16);
    drop(stream.subscribe(ReadFrom::Now));
    assert_eq!(stream.held_for_test(), (1, 1));
    stream.publish(deleted(0));
    assert_eq!(stream.held_for_test(), (0, 0), "let go of at the push");
    drop(stream.subscribe(ReadFrom::Now));
    let _kept = stream.subscribe(ReadFrom::Now);
    assert_eq!(
        stream.held_for_test(),
        (1, 0),
        "let go of at the subscription"
    );
}

/// The tee shares each kind it shares, once and in the order the session publishes it: a turn, a
/// root's prompt, an inbox change, a task, a child and a record with a row; and none of the rest:
/// a part, a recorded row, the gauge, the checklist, a history change and a record with no row.
#[tokio::test(start_paused = true)]
async fn a_root_s_tee_shares_its_kinds_once_each_in_order_and_nothing_else() {
    let store = Store::with_clock_for_test(clock()).await;
    let id = store
        .create_session(None, "test-profile")
        .await
        .expect("a session");
    let row = store
        .session_info(id)
        .await
        .expect("the row reads")
        .expect("the row");
    let settings = SessionSettings {
        level: Permission::Read,
        approvals: false,
        profile: "test-profile".to_string(),
        project: None,
        directory: std::path::PathBuf::from("/"),
        roots: Vec::new(),
        title: None,
        pinned: false,
    };
    let record = |row: Option<meka_store::SessionSummary>| {
        Event::Session(Box::new(SessionRecord {
            settings: settings.clone(),
            row,
            profile: ProfileFit {
                reads_images: Some(false),
            },
        }))
    };
    let turn = Uuid::new_v4();
    let prompt = PromptId(Uuid::new_v4());
    let item = meka_base::inbox::InboxItem {
        id: Uuid::new_v4(),
        session_id: id,
        class: InboxClass::Followup,
        origin: meka_base::inbox::InboxOrigin::Sent { source: None },
        body: "a word".to_string(),
        created_at: start_of_the_tests(),
        attempts: 0,
        not_before: None,
        last_error: None,
        appended_at: None,
        delivered_at: None,
        withdrawn_at: None,
        failure: None,
    };
    let task = BackgroundTask {
        id: "task".to_string(),
        session_id: id,
        tool: "shell_execute".to_string(),
        label: "a long build".to_string(),
        status: TaskStatus::Running,
        outcome: None,
        scratchpad_entry: None,
        started_at: start_of_the_tests(),
        finished_at: None,
        announced_at: None,
        delivered_at: None,
        subagent_id: None,
    };
    let child = Uuid::new_v4();
    let part = PartRef {
        turn_id: Some(turn),
        message: MessageRef(1),
        index: 0,
    };
    let table: Vec<(Event, Option<String>)> = vec![
        (
            Event::Turn(TurnEvent::Started(TurnOpening {
                turn_id: turn,
                source: meka_base::turn::TurnSource::Client,
                started_at: start_of_the_tests(),
                permission: Permission::Read,
                opened_on: OpenedOn::Nothing,
            })),
            Some(format!("started {turn}")),
        ),
        (Event::Part(PartEvent::Dropped { part }), None),
        (
            Event::Prompt(PromptEvent::Closed {
                id: prompt,
                outcome: PromptOutcome::Expired,
                asked: Asked::Elicitation,
            }),
            Some(format!("prompt closed {prompt:?}")),
        ),
        (
            Event::Recorded(Recorded {
                position: RowPosition(1),
                turn_id: Some(turn),
                written_in: Some(turn),
                at: start_of_the_tests(),
                row: Row::Rewind {
                    rows: Vec::new(),
                    turns: 0,
                },
                preview: None,
            }),
            None,
        ),
        (
            Event::Inbox(InboxChange::arrived(item.clone(), None)),
            Some(format!("inbox {} None Pending", item.id)),
        ),
        (
            Event::Context {
                used: 1,
                window: None,
            },
            None,
        ),
        (
            Event::Task(task.clone()),
            Some(format!("task {} Running", task.id)),
        ),
        (Event::Checklist(Vec::new()), None),
        (
            Event::Child(ChildEvent::Started {
                child,
                call: "call-1".to_string(),
                background: false,
            }),
            Some(format!(
                "child Started {{ child: {child}, call: \"call-1\", background: false }}"
            )),
        ),
        (
            Event::HistoryChanged {
                position: RowPosition(1),
                because: HistoryChange::Rewound,
            },
            None,
        ),
        (record(None), None),
        (record(Some(row)), Some(format!("session {id}"))),
    ];
    let stream = Arc::new(ProcessStream::new(&clock(), 64));
    let mut subscription = stream.subscribe(ReadFrom::Now);
    let mut tee = Tee::new(&stream, Sharing::Root, unlimited(), Entering::Stored(id));
    tee.opened();
    let mut expected = vec![format!("resident {id}")];
    for (event, shared) in table {
        tee.share(&event, None);
        expected.extend(shared);
    }
    drop(tee);
    expected.push(format!("released {id}"));
    assert_eq!(told(&mut subscription), expected);
}

// A resident session's share.

/// A tool a session at `read` puts to a person.
struct Deploy;

#[async_trait::async_trait]
impl meka_tools::Tool for Deploy {
    fn definition(&self) -> meka_provider::ToolDefinition {
        meka_provider::ToolDefinition {
            name: "deploy".to_string(),
            description: "Deploy.".to_string(),
            parameters: serde_json::json!({"type": "object", "properties": {}}),
            ..Default::default()
        }
    }

    fn required_permission(&self) -> Permission {
        Permission::Workspace
    }

    async fn execute(
        &self,
        _input: serde_json::Value,
        _context: meka_tools::ToolContext,
    ) -> Result<meka_tools::ToolOutput> {
        Ok(meka_tools::ToolOutput::text("deployed".to_string(), false))
    }
}

/// An item left for `row`'s session through another door, as a peer sends one.
async fn left_for(store: &Store, row: Uuid) -> Uuid {
    store
        .inbox_store()
        .enqueue(
            meka_store::inbox::NewInboxItem::from_parts(
                row,
                InboxClass::Followup,
                Some("peer".to_string()),
                "a word from a peer",
            )
            .expect("an item"),
        )
        .await
        .expect("enqueued")
        .id
}

/// A session's turns, its prompts and its inbox changes reach the process stream in the order its
/// own stream has them, and nothing else of what it publishes does: a turn opened on an item that
/// asks an approval and ends, then one that fails for good and gives up on its item after the
/// engine has ended it.
#[tokio::test(start_paused = true)]
async fn a_session_s_shared_events_reach_the_process_stream_in_its_own_order_and_nothing_else() {
    let session = Setup::new(vec![
        tool_round(vec![call("call-1", "deploy", serde_json::json!({}))]),
        text_round("done"),
        vec![MockEvent::Fail {
            message: "no".to_string(),
        }],
    ])
    .tools(vec![Arc::new(Deploy)])
    .approving_at(Permission::Read)
    .asking(ClientAnswers {
        approvals: true,
        elicitations: false,
        on_return: false,
        shows_reasoning: false,
    })
    .open()
    .await;
    let row = session.row.expect("the row");
    // Open first, so its residency is told ahead of what is compared.
    within(session.handle.status()).await.expect("open");
    let mut process = session.stream.subscribe(ReadFrom::Now);
    let (mut events, _) = attach(&session.handle, Observer {
        attends: Some(None),
        ..Observer::default()
    })
    .await;
    left_for(&session.store, row).await;
    session.handle.wake();
    let mut seen = Vec::new();
    let prompt = loop {
        let event = next(&mut events).await.event;
        seen.push(Arc::clone(&event));
        if let Event::Prompt(PromptEvent::Opened(prompt)) = &*event {
            break prompt.id;
        }
    };
    within(
        session
            .handle
            .answer(events.id(), prompt, Answer::Approval(ApprovalAnswer::Allow)),
    )
    .await
    .expect("answered");
    seen.extend(until_ended(&mut events).await.0);
    left_for(&session.store, row).await;
    session.handle.wake();
    let (rest, ended) = until_ended(&mut events).await;
    seen.extend(rest);
    assert_eq!(ended.ending.status, TurnStatus::Failed);

    let expected: Vec<String> = seen.iter().filter_map(|event| shared(event)).collect();
    assert_eq!(told(&mut process), expected);
    for kind in [
        "inbox",
        "started",
        "prompt opened",
        "prompt closed",
        "ended",
    ] {
        assert!(
            expected.iter().any(|said| said.starts_with(kind)),
            "{kind} is among what is compared: {expected:?}"
        );
    }
    assert!(
        seen.iter().any(|event| matches!(&**event, Event::Part(_))),
        "parts were published and are not shared"
    );
}

/// What a session shares carries the turn it was published in on its own stream: a turn opened on
/// an item, which asks an approval, is started and ended, its item delivered and its prompt
/// opened and closed in that turn on the process stream; the item's arrival ahead of it and a
/// change of a setting after it are shared in none.
#[tokio::test(start_paused = true)]
async fn a_session_shares_each_event_in_the_turn_it_was_published_in() {
    let session = Setup::new(vec![
        tool_round(vec![call("call-1", "deploy", serde_json::json!({}))]),
        text_round("done"),
    ])
    .tools(vec![Arc::new(Deploy)])
    .approving_at(Permission::Read)
    .asking(ClientAnswers {
        approvals: true,
        elicitations: false,
        on_return: false,
        shows_reasoning: false,
    })
    .open()
    .await;
    let mut process = session.stream.subscribe(ReadFrom::Now);
    let (mut events, _) = attach(&session.handle, Observer {
        attends: Some(None),
        ..Observer::default()
    })
    .await;
    let item = within(session.handle.enqueue(crate::handle::NewInboxItem {
        class: InboxClass::Followup,
        source: Some("peer".to_string()),
        body: "a word from a peer".to_string(),
        key: None,
    }))
    .await
    .expect("left")
    .item
    .id;
    session.handle.wake();
    let prompt = loop {
        if let Event::Prompt(PromptEvent::Opened(prompt)) = &*next(&mut events).await.event {
            break prompt.id;
        }
    };
    within(
        session
            .handle
            .answer(events.id(), prompt, Answer::Approval(ApprovalAnswer::Allow)),
    )
    .await
    .expect("answered");
    let (_, ended) = until_ended(&mut events).await;
    within(session.handle.set(SettingChange::Pinned(true)))
        .await
        .expect("pinned");
    let turn = Some(ended.turn_id);

    let mut told = Vec::new();
    while let Some(Some(published)) = process.next().now_or_never() {
        let said = match &*published.event {
            ProcessEvent::Turn {
                event: TurnEvent::Started(_),
                ..
            } => "started".to_string(),
            ProcessEvent::Turn {
                event: TurnEvent::Ended(_),
                ..
            } => "ended".to_string(),
            ProcessEvent::Prompt {
                event: PromptEvent::Opened(_),
                ..
            } => "prompt opened".to_string(),
            ProcessEvent::Prompt {
                event: PromptEvent::Closed { .. },
                ..
            } => "prompt closed".to_string(),
            ProcessEvent::Inbox { change, .. } if change.item.id == item => {
                format!("item {:?}", change.item.state())
            }
            ProcessEvent::Session(_) => "session".to_string(),
            _ => continue,
        };
        told.push((said, published.turn));
    }
    let at = |said: &str| (said.to_string(), turn);
    let between = |said: &str| (said.to_string(), None);
    assert_eq!(told, [
        between("item Pending"),
        at("started"),
        at("item Appended"),
        at("session"),
        at("item Delivered"),
        at("prompt opened"),
        at("prompt closed"),
        at("ended"),
        between("session"),
    ]);
}

/// The items a turn that failed puts off, and those it gives up on, are each told with its failure:
/// put off for an upstream out of credit, given up on for a failure waiting cannot change.
#[tokio::test(start_paused = true)]
async fn the_items_a_failed_turn_puts_off_or_gives_up_on_are_told_with_its_failure() {
    let session = Setup::new(vec![
        vec![MockEvent::FailExhausted {
            message: "out of credit".to_string(),
            resets_after_secs: None,
        }],
        vec![MockEvent::Fail {
            message: "refused for good".to_string(),
        }],
    ])
    .open()
    .await;
    let row = session.row.expect("the row");
    let item = left_for(&session.store, row).await;
    let mut process = session.stream.subscribe(ReadFrom::Now);
    let mut events = attach(&session.handle, Observer::default()).await.0;
    for state in [InboxState::Pending, InboxState::Withdrawn] {
        session.handle.wake();
        until_ended(&mut events).await;
        let changed = held(&mut process)
            .into_iter()
            .filter_map(|event| match &*event {
                ProcessEvent::Inbox { change, .. }
                    if change.item.id == item && change.was == Some(InboxState::Pending) =>
                {
                    Some(change.clone())
                }
                _ => None,
            })
            .next_back()
            .expect("the item's change is told");
        assert_eq!(changed.item.state(), state, "{changed:?}");
        let failure = changed.failure.as_deref().map(MekaError::to_string);
        let cause = match state {
            InboxState::Pending => "out of credit",
            _ => "refused for good",
        };
        assert!(
            failure
                .as_deref()
                .is_some_and(|failure| failure.contains(cause)),
            "{failure:?}"
        );
        // Due again once its wait is over.
        tokio::time::advance(Duration::from_secs(10)).await;
    }
}

/// The items a session's own turn was offered, refused for the profile it runs on, are told put
/// off with the refusal.
#[tokio::test(start_paused = true)]
async fn the_items_a_wake_refused_for_its_profile_puts_off_are_told_with_the_refusal() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install
        .runtime_with(&scripts, RuntimeSettings {
            inbox_retry_ceiling: Duration::from_secs(3600),
            ..settings()
        })
        .await;
    let store = runtime.store_for_test();
    let id = stored(&install, &runtime).await;
    let handle = runtime.session(id);
    answered(handle.status()).await.expect("opens");
    lose_its_profile(&store, id).await;
    let mut process = runtime.subscribe(ReadFrom::Now);
    let left = answered(handle.enqueue(item("waiting work")))
        .await
        .expect("left")
        .item;
    answered(handle.status()).await.expect("serves");
    let put_off = held(&mut process)
        .into_iter()
        .find_map(|event| match &*event {
            ProcessEvent::Inbox { change, .. }
                if change.item.id == left.id && change.item.attempts == 1 =>
            {
                Some(change.clone())
            }
            _ => None,
        })
        .expect("the put-off is told");
    assert!(
        matches!(
            put_off.failure.as_deref(),
            Some(MekaError::ProfileNotServed { .. })
        ),
        "{put_off:?}"
    );
}

// What the runtime tells.

/// A session created with its row is told created, then resident once it is open, then its turn;
/// released when it is let go; and opened again, only resident.
#[tokio::test(start_paused = true)]
async fn a_session_created_with_its_row_is_told_created_then_resident_and_opened_again_resident() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let mut process = runtime.subscribe(ReadFrom::Now);
    let handle = answered(runtime.create(install.session()))
        .await
        .expect("created");
    let id = handle.id().expect("its row is written");
    answered(handle.status()).await.expect("open");
    assert_eq!(told(&mut process), [
        format!("created {id}"),
        format!("resident {id}, created")
    ]);
    scripts.give(id, vec![text_round("hello")]);
    run_a_turn(&handle, "hi").await;
    let turn = told(&mut process);
    assert!(
        turn.first().is_some_and(|said| said.starts_with("started"))
            && turn.last().is_some_and(|said| said.starts_with("ended")),
        "{turn:?}"
    );
    answered(handle.release(Undelivered::Stay))
        .await
        .expect("released");
    assert_eq!(told(&mut process), [format!("released {id}")]);
    answered(runtime.session(id).status())
        .await
        .expect("opened again");
    assert_eq!(told(&mut process), [format!("resident {id}")]);
}

/// A stored session is told resident by its id once it is open: what only a session held here
/// shows of itself is there to read by then, the checklist its conversation left among it, read in
/// the step the event is read in. Let go, it is told released by its id. The session's task goes on
/// as the reader is handed the event, so one opening proves little: enough of them that a session
/// told resident before it is open is read so at least once.
#[tokio::test(start_paused = true)]
async fn a_stored_session_is_told_resident_once_it_is_open_and_released_once_let_go() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let id = stored(&install, &runtime).await;
    scripts.give(id, vec![
        meka_agent::testing::checklist_call_round(
            "add-1",
            "checklist_add",
            serde_json::json!({"items": ["finish the report"]}),
        ),
        text_round("first"),
    ]);
    let handle = runtime.session(id);
    run_a_turn(&handle, "hello").await;
    answered(handle.release(Undelivered::Stay))
        .await
        .expect("released");

    let mut process = runtime.subscribe(ReadFrom::Now);
    for opening in 0..32 {
        let handle = runtime.session(id);
        let resident = loop {
            let published = answered(process.next()).await.expect("the stream goes on");
            if matches!(&*published.event, ProcessEvent::Resident { .. }) {
                break published.event;
            }
        };
        let (_, live) = runtime.lookup(id).expect("resident here");
        assert!(
            matches!(
                &*resident,
                ProcessEvent::Resident {
                    id: told,
                    whose: Sharing::Root,
                    created: false,
                } if *told == id
            ),
            "opening {opening}: {resident:?}"
        );
        assert!(live.settings.is_some(), "opening {opening}: {live:?}");
        assert!(
            live.checklist
                .iter()
                .any(|item| item.text == "finish the report"),
            "opening {opening}: {:?}",
            live.checklist
        );
        answered(handle.release(Undelivered::Stay))
            .await
            .expect("released");
        assert_eq!(
            told(&mut process),
            [format!("released {id}")],
            "opening {opening}"
        );
    }
}

/// Nothing of a session's residency is told while the process is leaving: a stored session opened
/// once leaving has begun is not told resident, and neither it nor one told resident before is
/// told released as it is let go.
#[tokio::test(start_paused = true)]
async fn nothing_of_a_session_s_residency_is_told_while_the_process_is_leaving() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let id = stored(&install, &runtime).await;
    let before = answered(runtime.create(install.session()))
        .await
        .expect("created");
    answered(before.status()).await.expect("open");
    let mut process = runtime.subscribe(ReadFrom::Now);

    runtime.begin_leaving();
    let opened = runtime.session(id);
    answered(opened.status())
        .await
        .expect("opened while leaving");
    for handle in [&opened, &before] {
        answered(handle.release(Undelivered::Stay))
            .await
            .expect("released");
    }
    assert_eq!(told(&mut process), Vec::<String>::new());
}

/// A session whose row its first turn writes is told nothing before it: a setting changed meanwhile
/// is not carried. Its first record with a row tells it created, then resident, ahead of the turn.
#[tokio::test(start_paused = true)]
async fn a_session_created_at_its_first_turn_is_told_created_then_resident_ahead_of_its_turn() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let mut process = runtime.subscribe(ReadFrom::Now);
    scripts.give_unwritten(vec![text_round("hello")]);
    let handle = answered(runtime.create(NewSession {
        write_row: WriteRow::AtFirstTurn,
        ..install.session()
    }))
    .await
    .expect("created");
    answered(handle.set(SettingChange::Title(Some("named".to_string()))))
        .await
        .expect("titled");
    assert_eq!(told(&mut process), Vec::<String>::new());
    run_a_turn(&handle, "hi").await;
    let id = handle.id().expect("its row is written");
    let told = told(&mut process);
    assert_eq!(
        told.get(..2),
        Some(&[format!("created {id}"), format!("resident {id}, created")][..]),
        "{told:?}"
    );
    assert!(
        told.get(2).is_some_and(|said| said.starts_with("started")),
        "{told:?}"
    );
}

/// An opening that fails tells nothing.
#[tokio::test(start_paused = true)]
async fn an_opening_that_fails_tells_nothing() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let id = stored(&install, &runtime).await;
    let mut process = runtime.subscribe(ReadFrom::Now);
    let refused = answered(
        runtime
            .session_with(id, OpenOptions {
                profile: Some("missing".to_string()),
                ..OpenOptions::default()
            })
            .status(),
    )
    .await;
    assert!(refused.is_err(), "{refused:?}");
    assert_eq!(told(&mut process), Vec::<String>::new());
}

/// A session deleted as it is let go for idleness is told deleted row by row, its sub-agents'
/// included, then released. The stream is read from once the session has answered, which it does
/// only once it is open and told resident: `create` is answered as the opening ends, ahead of both.
#[tokio::test(start_paused = true)]
async fn a_session_deleted_for_idleness_is_told_deleted_row_by_row_then_released() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install
        .runtime_with(&scripts, RuntimeSettings {
            delete_when_idle: true,
            ..idle_after_a_minute()
        })
        .await;
    let store = runtime.store_for_test();
    let handle = answered(runtime.create(install.session()))
        .await
        .expect("created");
    let id = handle.id().expect("its row is written");
    let (child, lock) = store
        .create_child_session_for_test(
            id,
            None,
            Vec::new(),
            None,
            "read".to_string(),
            "test-profile".to_string(),
        )
        .await
        .expect("a sub-agent's row");
    drop(lock);
    let tree: Vec<String> = store
        .load_session_tree(id)
        .await
        .expect("the tree")
        .iter()
        .rev()
        .map(|row| format!("deleted {}", row.id))
        .collect();
    assert!(tree.contains(&format!("deleted {child}")), "{tree:?}");
    answered(handle.status()).await.expect("open");
    let mut process = runtime.subscribe(ReadFrom::Now);
    wait(61).await;
    assert!(!store.session_exists(id).await.expect("reads"), "deleted");
    let mut expected = tree;
    expected.push(format!("released {id}"));
    assert_eq!(told(&mut process), expected);
}

/// A dormant session's change is told once it is written, and a change that writes nothing is not.
#[tokio::test(start_paused = true)]
async fn a_dormant_session_s_change_is_told_once_written_and_not_when_it_changes_nothing() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let id = stored(&install, &runtime).await;
    let mut process = runtime.subscribe(ReadFrom::Now);
    let catalog = runtime.catalog();
    for _ in 0..2 {
        answered(catalog.set(id, SettingChange::Pinned(true)))
            .await
            .expect("pinned");
    }
    let held = held(&mut process);
    assert_eq!(held.len(), 1, "{held:?}");
    assert!(
        matches!(&*held[0], ProcessEvent::Session(record) if record.id() == Some(id) && record.settings.pinned),
        "{held:?}"
    );
}

/// A subscriber that reads nothing holds nothing up: every command is answered and a turn runs to
/// its end, and once more is published than it may hold, it is told its gap and goes on from the
/// newest.
#[tokio::test(start_paused = true)]
async fn a_subscriber_that_reads_nothing_is_told_its_gap_and_holds_nothing_up() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let handle = answered(runtime.create(install.session()))
        .await
        .expect("created");
    let id = handle.id().expect("its row is written");
    let mut process = runtime.subscribe(ReadFrom::Now);
    for number in 0..300 {
        answered(handle.set(SettingChange::Title(Some(format!("title {number}")))))
            .await
            .expect("titled");
    }
    scripts.give(id, vec![text_round("hello")]);
    run_a_turn(&handle, "hi").await;
    let told = told(&mut process);
    assert_eq!(told.first().map(String::as_str), Some("gap Some(256)"));
    assert!(
        told.last().is_some_and(|said| said.starts_with("ended")),
        "{told:?}"
    );
    assert!(told.len() < 60, "goes on from the newest: {}", told.len());
}

/// A shutdown lets every session go and tells none of it, its leaving begun, then closes the
/// stream: a subscriber reads nothing but the stream's end, and one that subscribes after is handed
/// nothing.
#[tokio::test(start_paused = true)]
async fn a_shutdown_tells_none_of_its_releases_and_closes_the_stream() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    for _ in 0..2 {
        let handle = answered(runtime.create(install.session()))
            .await
            .expect("created");
        answered(handle.status()).await.expect("open");
    }
    let mut process = runtime.subscribe(ReadFrom::Now);
    let later = runtime.clone();
    let report = answered(runtime.shutdown()).await;
    assert_eq!(report.released.len(), 2, "both let go");
    let mut told = Vec::new();
    while let Some(published) = answered(process.next()).await {
        told.push(said(&published.event));
    }
    assert_eq!(told, Vec::<String>::new());
    assert!(
        answered(later.subscribe(ReadFrom::Now).next())
            .await
            .is_none()
    );
}
