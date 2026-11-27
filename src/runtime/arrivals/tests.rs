//! What arrives for a session while its turn runs, on the real engine: runtimes opened over a store
//! file in a temporary directory, a scripted provider for each session, the store's clock following
//! tokio's paused one. A test paces itself on an answer or an event; a wait a deadlock would make
//! endless is bounded by [`within`].

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use meka_base::{
    clock::Clock,
    config::{CliOverrides, Environment, ResolvedConfig},
    conversation::{InboxClass, PromptRetention},
    paths::Directories,
    permission::Permission,
    task::TaskStatus,
    turn::CancelReason,
};
use meka_provider::mock::{MockEvent, MockProvider, MockStopReason, text_round};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::*;
use crate::runtime::{
    event::{Event, TurnEvent},
    handle::{NewInboxItem, NewTurn, TurnInput, TurnOrigin, Undelivered},
    observer::{Observer, Subscription},
    process::{NewSession, Runtime, RuntimeSettings, RuntimeSetup, Serves, WriteRow},
    prompt::ClientAnswers,
};

/// `future`, which must end: under a paused clock the bound is reached only when nothing else can
/// run, which is a deadlock.
async fn within<T>(future: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(3600), future)
        .await
        .expect("the runtime does not wait forever")
}

/// `future`, which must end within `seconds` of the paused clock.
async fn in_seconds<T>(seconds: u64, future: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(seconds), future)
        .await
        .expect("it came in time")
}

/// Let `seconds` pass on the paused clock, and everything they bring run to its end.
async fn wait(seconds: u64) {
    tokio::time::sleep(Duration::from_secs(seconds)).await;
}

/// An installation in a temporary directory, one clock for every runtime opened over it.
struct Install {
    root: tempfile::TempDir,
    directories: Directories,
    clock: Clock,
}

const CONFIG: &str = "default_profile = \"test-profile\"\n\n[accounts.test]\nbackend = \
                      \"openai-chat-completions\"\nbase_url = \"http://127.0.0.1:9/\"\n\n\
                      [profiles.test-profile]\naccount = \"test\"\nmodel = \"test-model\"\n\n\
                      [background]\nenabled = true\n";

impl Install {
    fn new() -> Self {
        let root = tempfile::tempdir().expect("a temporary directory");
        let config = root.path().join("config");
        let data = root.path().join("data");
        std::fs::create_dir_all(&config).expect("the config directory");
        std::fs::create_dir_all(&data).expect("the data directory");
        std::fs::create_dir_all(root.path().join("work")).expect("the working directory");
        std::fs::write(config.join("config.toml"), CONFIG).expect("config.toml");
        Self {
            directories: Directories::new(Some(config), Some(data)),
            root,
            clock: Clock::following_tokio_for_test("2030-01-01T00:00:00Z".parse().expect("a time")),
        }
    }

    async fn open(&self, scripts: &Arc<Scripts>, serves: Serves) -> Runtime {
        let config = ResolvedConfig::resolve(
            CliOverrides::default(),
            &Environment::default(),
            &self.directories,
        );
        Runtime::open(RuntimeSetup {
            one_shot: false,
            mcp_without_servers: true,
            serving: None,
            item_error_text: None,
            item_reason_text: None,
            config,
            clock: self.clock.clone(),
            serves,
            settings: RuntimeSettings {
                idle_release: None,
                delete_when_idle: false,
                max_concurrent_turns: None,
                inbox_retry_ceiling: Duration::from_secs(3600),
                reattach_grace: Duration::from_secs(30),
                shutdown_grace: Duration::from_secs(5),
                replay_events: 256,
                default_directory: None,
            },
            providers: Some(scripts.factory()),
            tools: Vec::new(),
        })
        .await
        .expect("the runtime opens")
        .runtime
    }

    fn session(&self) -> NewSession {
        NewSession {
            level: Permission::Read,
            approvals: false,
            profile: None,
            project: None,
            directory: self.root.path().join("work"),
            roots: Vec::new(),
            run_roots: Vec::new(),
            readable_roots: Vec::new(),
            answers: ClientAnswers::default(),
            write_row: WriteRow::Now,
            token_id: None,
        }
    }
}

/// One scripted provider a session, by the session's id.
#[derive(Default)]
struct Scripts {
    by_session: Mutex<HashMap<Option<Uuid>, Arc<MockProvider>>>,
}

impl Scripts {
    fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    fn give(&self, id: Uuid, rounds: Vec<Vec<MockEvent>>) -> Arc<MockProvider> {
        let provider = Arc::new(MockProvider::from_rounds(rounds));
        meka_base::sync::lock(&self.by_session).insert(Some(id), Arc::clone(&provider));
        provider
    }

    fn factory(self: &Arc<Self>) -> meka_provider::ProviderFactory {
        let scripts = Arc::clone(self);
        Arc::new(move |session| {
            let provider: Arc<dyn meka_provider::Provider> =
                meka_base::sync::lock(&scripts.by_session)
                    .entry(session)
                    .or_insert_with(|| Arc::new(MockProvider::from_rounds(Vec::new())))
                    .clone();
            provider
        })
    }
}

/// A session resident in `runtime` and watched, which runs on `rounds`, its turn started.
struct Running {
    handle: SessionHandle,
    events: Subscription,
    provider: Arc<MockProvider>,
    id: Uuid,
}

async fn running(
    install: &Install,
    runtime: &Runtime,
    scripts: &Scripts,
    rounds: Vec<Vec<MockEvent>>,
) -> Running {
    let session = resident(install, runtime, scripts, rounds).await;
    start(&session.handle).await;
    within(session.provider.streams_reach(1)).await;
    session
}

/// A session resident in `runtime` and watched, idle, which runs on `rounds`.
async fn resident(
    install: &Install,
    runtime: &Runtime,
    scripts: &Scripts,
    rounds: Vec<Vec<MockEvent>>,
) -> Running {
    let created = within(runtime.create(install.session()))
        .await
        .expect("created");
    let id = created.id().expect("its row is written");
    within(created.release(Undelivered::Stay))
        .await
        .expect("released");
    let provider = scripts.give(id, rounds);
    let handle = runtime.session(id);
    let events = within(handle.attach(Observer::default()))
        .await
        .expect("attached");
    Running {
        handle,
        events,
        provider,
        id,
    }
}

/// Start a turn on a person's words.
async fn start(handle: &SessionHandle) {
    within(handle.start(NewTurn {
        input: TurnInput::words("go".to_string(), Vec::new()).expect("words"),
        origin: TurnOrigin::Person,
        if_unanswered: PromptRetention::Keep,
        held: false,
    }))
    .await
    .expect("admitted");
}

/// A reply that streams its start and holds the rest until `gate`, ending at once on a stop.
fn holding(gate: &CancellationToken) -> Vec<MockEvent> {
    vec![
        MockEvent::Text {
            text: "partial".to_string(),
        },
        MockEvent::Hold { gate: gate.clone() },
        MockEvent::MessageEnd {
            stop_reason: MockStopReason::EndTurn,
        },
    ]
}

/// A reply that takes its time to stop: a stop waits it out.
fn stalled() -> Vec<MockEvent> {
    vec![
        MockEvent::Text {
            text: "partial".to_string(),
        },
        MockEvent::Stall { ms: 60_000 },
        MockEvent::MessageEnd {
            stop_reason: MockStopReason::EndTurn,
        },
    ]
}

fn item(class: InboxClass, body: &str) -> NewInboxItem {
    NewInboxItem {
        class,
        source: None,
        body: body.to_string(),
        key: None,
    }
}

/// An item left for session `id` by a door that tells nobody: another process, say.
async fn left(store: &Store, id: Uuid, class: InboxClass, body: &str) -> Uuid {
    store
        .inbox_store()
        .enqueue(
            meka_store::inbox::NewInboxItem::from_parts(id, class, None, body.to_string())
                .expect("an item"),
        )
        .await
        .expect("left")
        .id
}

/// Whether request `index` of `provider` carries `words`.
fn carries(provider: &MockProvider, index: usize, words: &str) -> bool {
    provider
        .streams()
        .get(index)
        .is_some_and(|request| format!("{:?}", request.messages).contains(words))
}

/// The end of the next turn `events` is told of.
async fn next_end(events: &mut Subscription) -> crate::runtime::event::TurnClosing {
    loop {
        let published = within(events.next())
            .await
            .expect("the subscription goes on");
        if let Event::Turn(TurnEvent::Ended(closing)) = &*published.event {
            return closing.clone();
        }
    }
}

// The interrupt.

/// An interrupt left through the handle cuts the request in flight at once: the next request
/// carries it with no time passing.
#[tokio::test(start_paused = true)]
async fn an_interrupt_left_through_the_handle_cuts_the_request_in_flight_at_once() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.open(&scripts, Serves::Held).await;
    let gate = CancellationToken::new();
    let turn = running(&install, &runtime, &scripts, vec![
        holding(&gate),
        text_round("heard"),
    ])
    .await;

    let left_at = Instant::now();
    within(
        turn.handle
            .enqueue(item(InboxClass::Interrupt, "stop that")),
    )
    .await
    .expect("left");
    within(turn.provider.streams_reach(2)).await;
    assert!(
        left_at.elapsed() < Duration::from_millis(1),
        "cut after {:?}",
        left_at.elapsed()
    );
    assert!(carries(&turn.provider, 1, "stop that"));
}

/// An interrupt another process left is found by the process's read within the second, under
/// every `Serves`: a process that serves nothing still cuts its turn for it.
#[tokio::test(start_paused = true)]
async fn an_interrupt_another_process_left_cuts_the_request_within_a_second() {
    for serves in [Serves::Held, Serves::Nothing] {
        let install = Install::new();
        let scripts = Scripts::new();
        let runtime = install.open(&scripts, serves).await;
        let gate = CancellationToken::new();
        let turn = running(&install, &runtime, &scripts, vec![
            holding(&gate),
            text_round("heard"),
        ])
        .await;

        let left_at = Instant::now();
        left(
            &runtime.store_for_test(),
            turn.id,
            InboxClass::Interrupt,
            "stop that",
        )
        .await;
        in_seconds(10, turn.provider.streams_reach(2)).await;
        assert!(
            left_at.elapsed() <= meka_agent::INTERRUPT_POLL_INTERVAL,
            "{serves:?}: cut after {:?}",
            left_at.elapsed()
        );
        assert!(carries(&turn.provider, 1, "stop that"), "{serves:?}");
    }
}

/// An interrupt left through the handle is in the cell at once whatever the process reports a
/// moment after from a read made before it: a report adds, and takes nothing out.
#[tokio::test(start_paused = true)]
async fn an_interrupt_left_through_the_handle_stays_whatever_the_process_reports_after() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.open(&scripts, Serves::Held).await;
    let gate = CancellationToken::new();
    let turn = running(&install, &runtime, &scripts, vec![
        holding(&gate),
        text_round("heard"),
    ])
    .await;

    let left_at = Instant::now();
    let enqueued = turn
        .handle
        .enqueue(item(InboxClass::Interrupt, "stop that"));
    // A report read before the item was left, which does not hold it.
    turn.handle.interrupts_waiting(Vec::new());
    within(enqueued).await.expect("left");
    within(turn.provider.streams_reach(2)).await;
    assert!(
        left_at.elapsed() < Duration::from_millis(1),
        "cut after {:?}",
        left_at.elapsed()
    );
}

/// An interrupt withdrawn through the handle before the round is cut for it does not cut it.
#[tokio::test(start_paused = true)]
async fn an_interrupt_withdrawn_through_the_handle_before_the_cut_does_not_cut_the_request() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.open(&scripts, Serves::Held).await;
    let gate = CancellationToken::new();
    let mut turn = running(&install, &runtime, &scripts, vec![
        holding(&gate),
        text_round("cut"),
    ])
    .await;

    let interrupt = left(
        &runtime.store_for_test(),
        turn.id,
        InboxClass::Interrupt,
        "stop that",
    )
    .await;
    // Told as the process tells it, and taken back in the same breath: the withdrawal is served
    // ahead of the turn's next look.
    turn.handle.interrupts_waiting(vec![interrupt]);
    let withdrawn = turn.handle.withdraw(interrupt);
    within(withdrawn).await.expect("taken back");
    wait(3).await;
    assert_eq!(turn.provider.streams().len(), 1, "the request was cut");
    gate.cancel();
    next_end(&mut turn.events).await;
}

// The boundary.

/// A steer left while a round runs, through the handle and by another process, is in the next
/// request.
#[tokio::test(start_paused = true)]
async fn a_steer_left_during_a_round_is_in_the_next_request() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.open(&scripts, Serves::Held).await;
    let gate = CancellationToken::new();
    let mut turn = running(&install, &runtime, &scripts, vec![
        holding(&gate),
        text_round("steered"),
    ])
    .await;

    within(
        turn.handle
            .enqueue(item(InboxClass::Steer, "through the handle")),
    )
    .await
    .expect("left");
    left(
        &runtime.store_for_test(),
        turn.id,
        InboxClass::Steer,
        "from elsewhere",
    )
    .await;
    // A steer waits for the boundary: neither cuts the request.
    wait(3).await;
    assert_eq!(turn.provider.streams().len(), 1, "a steer cut the request");
    gate.cancel();
    within(turn.provider.streams_reach(2)).await;
    assert!(carries(&turn.provider, 1, "through the handle"));
    assert!(carries(&turn.provider, 1, "from elsewhere"));
    // The same turn's, not one opened on them after it.
    assert_eq!(
        turn.provider.streams()[1].turn_origin,
        Some(meka_base::turn::TurnSource::Client)
    );
    next_end(&mut turn.events).await;
}

/// An interrupt a boundary took does not cut the next request: the cell lets it go as it is
/// taken.
#[tokio::test(start_paused = true)]
async fn an_interrupt_taken_does_not_cut_the_next_request() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.open(&scripts, Serves::Held).await;
    let gate = CancellationToken::new();
    let mut turn = running(&install, &runtime, &scripts, vec![
        holding(&gate),
        text_round("heard"),
    ])
    .await;

    within(
        turn.handle
            .enqueue(item(InboxClass::Interrupt, "stop that")),
    )
    .await
    .expect("left");
    let closing = next_end(&mut turn.events).await;
    assert_eq!(
        closing.ending.status,
        meka_base::turn::TurnStatus::Succeeded,
        "{closing:?}"
    );
    assert_eq!(turn.provider.streams().len(), 2);
}

/// A cut for an interrupt that no longer waits finds nothing, costs one request repeated, and is
/// not made again for the same interrupt, whatever the process reports of it after.
#[tokio::test(start_paused = true)]
async fn a_cut_that_found_nothing_is_not_made_again_for_the_same_interrupt() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.open(&scripts, Serves::Held).await;
    let first = CancellationToken::new();
    let second = CancellationToken::new();
    let mut turn = running(&install, &runtime, &scripts, vec![
        holding(&first),
        holding(&second),
        text_round("never asked"),
    ])
    .await;

    let gone = Uuid::new_v4();
    turn.handle.interrupts_waiting(vec![gone]);
    within(turn.provider.streams_reach(2)).await;
    turn.handle.interrupts_waiting(vec![gone]);
    wait(3).await;
    assert_eq!(turn.provider.streams().len(), 2, "cut again");
    second.cancel();
    next_end(&mut turn.events).await;
}

/// A boundary whose read fails lets go of the interrupts the cell held all the same: the request
/// is cut once, and the one that follows is not.
#[tokio::test(start_paused = true)]
async fn a_boundary_whose_read_fails_lets_go_of_the_interrupts_all_the_same() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.open(&scripts, Serves::Held).await;
    let first = CancellationToken::new();
    let second = CancellationToken::new();
    let mut turn = running(&install, &runtime, &scripts, vec![
        holding(&first),
        holding(&second),
        text_round("heard"),
    ])
    .await;
    let store = runtime.store_for_test();
    let interrupt = left(&store, turn.id, InboxClass::Interrupt, "stop that").await;

    store
        .run_sql_for_test("ALTER TABLE inbox_items RENAME TO inbox_items_away")
        .await;
    turn.handle.interrupts_waiting(vec![interrupt]);
    within(turn.provider.streams_reach(2)).await;
    wait(3).await;
    let requests = turn.provider.streams().len();
    store
        .run_sql_for_test("ALTER TABLE inbox_items_away RENAME TO inbox_items")
        .await;
    assert_eq!(requests, 2, "cut again");
    // What still waits is the next boundary's, which reads the store.
    second.cancel();
    within(turn.provider.streams_reach(3)).await;
    assert!(carries(&turn.provider, 2, "stop that"));
    next_end(&mut turn.events).await;
}

/// An interrupt a boundary took, which the cell never held, is not put in it by a report read
/// before the boundary stamped it: the next request is not cut for it.
#[tokio::test(start_paused = true)]
async fn an_interrupt_a_boundary_took_is_not_put_back_by_a_report_read_before() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.open(&scripts, Serves::Held).await;
    let first = CancellationToken::new();
    let second = CancellationToken::new();
    let mut turn = running(&install, &runtime, &scripts, vec![
        holding(&first),
        holding(&second),
        text_round("never asked"),
    ])
    .await;

    let interrupt = left(
        &runtime.store_for_test(),
        turn.id,
        InboxClass::Interrupt,
        "stop that",
    )
    .await;
    // The round ends before the process reads: the boundary takes the interrupt from the store.
    first.cancel();
    within(turn.provider.streams_reach(2)).await;
    assert!(carries(&turn.provider, 1, "stop that"));
    // As the process tells it from a read made before the stamp.
    turn.handle.interrupts_waiting(vec![interrupt]);
    wait(3).await;
    assert_eq!(
        turn.provider.streams().len(),
        2,
        "cut for what the turn took"
    );
    second.cancel();
    next_end(&mut turn.events).await;
}

/// A report served while no turn is in flight puts nothing in the cell: the next turn's first
/// request is not cut for it.
#[tokio::test(start_paused = true)]
async fn a_report_served_while_no_turn_is_in_flight_does_not_cut_the_next_turn() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.open(&scripts, Serves::Held).await;
    let gate = CancellationToken::new();
    let mut session = resident(&install, &runtime, &scripts, vec![
        holding(&gate),
        text_round("cut"),
    ])
    .await;

    // A read made while a turn was in flight, of an interrupt taken since.
    session.handle.interrupts_waiting(vec![Uuid::new_v4()]);
    start(&session.handle).await;
    within(session.provider.streams_reach(1)).await;
    wait(3).await;
    assert_eq!(session.provider.streams().len(), 1, "the request was cut");
    gate.cancel();
    next_end(&mut session.events).await;
}

/// What the cell holds when a flight ends without a boundary after it is let go with the
/// flight: the next turn's first request is not cut for it.
#[tokio::test(start_paused = true)]
async fn the_cell_is_emptied_where_the_flight_ends() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.open(&scripts, Serves::Held).await;
    let gate = CancellationToken::new();
    let mut turn = running(&install, &runtime, &scripts, vec![
        stalled(),
        holding(&gate),
        text_round("cut"),
    ])
    .await;

    let stopping = turn.handle.stop(None, CancelReason::Client);
    // Served while the stalled reply holds the flight, of an interrupt taken since.
    turn.handle.interrupts_waiting(vec![Uuid::new_v4()]);
    within(stopping).await.expect("stopped");
    next_end(&mut turn.events).await;
    start(&turn.handle).await;
    within(turn.provider.streams_reach(2)).await;
    wait(3).await;
    assert_eq!(turn.provider.streams().len(), 2, "the request was cut");
    gate.cancel();
    next_end(&mut turn.events).await;
}

/// What the turn carries cuts nothing and does not arrive again: a turn whose opening's save
/// was refused carries an interrupt that still waits, which the process reports and a boundary
/// reads.
#[tokio::test(start_paused = true)]
async fn an_interrupt_the_turn_carries_neither_cuts_it_nor_arrives_again() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.open(&scripts, Serves::Held).await;
    let gate = CancellationToken::new();
    // Held before any of the reply arrives, so the prompt's save is not tried again before the
    // cut.
    let mut session = resident(&install, &runtime, &scripts, vec![
        vec![
            MockEvent::Hold { gate: gate.clone() },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::EndTurn,
            },
        ],
        text_round("heard"),
    ])
    .await;
    let store = runtime.store_for_test();

    store
        .run_sql_for_test(
            "CREATE TRIGGER refuse_saves BEFORE INSERT ON messages BEGIN SELECT RAISE(ABORT, \
             'refused'); END;",
        )
        .await;
    let carried = left(
        &store,
        session.id,
        InboxClass::Interrupt,
        "what it opened on",
    )
    .await;
    session.handle.wake();
    within(session.provider.streams_reach(1)).await;
    store.run_sql_for_test("DROP TRIGGER refuse_saves").await;
    // The process reads the carried interrupt meanwhile, still waiting.
    wait(3).await;
    assert_eq!(
        session.provider.streams().len(),
        1,
        "cut for what the turn carries"
    );
    within(
        session
            .handle
            .enqueue(item(InboxClass::Interrupt, "a new one")),
    )
    .await
    .expect("left");
    within(session.provider.streams_reach(2)).await;
    let next = format!("{:?}", session.provider.streams()[1].messages);
    assert!(next.contains("a new one"), "{next}");
    assert_eq!(
        next.matches(&format!("item_id: Some({carried})")).count(),
        1,
        "{next}"
    );
    next_end(&mut session.events).await;
}

// The reads.

/// While a request is in flight the turn reads nothing from the store for an interrupt: the
/// process reads for it.
#[tokio::test(start_paused = true)]
async fn a_request_in_flight_reads_nothing_from_the_store_for_an_interrupt() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.open(&scripts, Serves::Held).await;
    let gate = CancellationToken::new();
    let mut turn = running(&install, &runtime, &scripts, vec![holding(&gate)]).await;

    wait(10).await;
    let (one_session, busy_sessions) = runtime
        .store_for_test()
        .inbox_store()
        .interrupt_reads_for_test();
    assert_eq!(one_session, 0, "the turn read the store");
    assert!(busy_sessions > 0, "the process read nothing");
    gate.cancel();
    next_end(&mut turn.events).await;
}

/// A process with no turn in flight reads nothing for interrupts.
#[tokio::test(start_paused = true)]
async fn a_process_with_no_turn_in_flight_reads_nothing_for_interrupts() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.open(&scripts, Serves::Held).await;
    let created = within(runtime.create(install.session()))
        .await
        .expect("created");
    within(created.status()).await.expect("serves");

    wait(30).await;
    assert_eq!(
        runtime
            .store_for_test()
            .inbox_store()
            .interrupt_reads_for_test(),
        (0, 0)
    );
}

/// The process's reads end at a shutdown ahead of the sessions' release, and with the process.
#[tokio::test(start_paused = true)]
async fn the_reads_for_turns_in_flight_end_at_a_shutdown_and_with_the_process() {
    for dropped in [false, true] {
        let install = Install::new();
        let scripts = Scripts::new();
        let runtime = install.open(&scripts, Serves::Held).await;
        let store = runtime.store_for_test();
        let _turn = running(&install, &runtime, &scripts, vec![stalled()]).await;
        wait(2).await;
        let before = store.inbox_store().interrupt_reads_for_test().1;
        assert!(before > 0, "the process read nothing");
        if dropped {
            drop(runtime);
            wait(5).await;
        } else {
            // The stalled reply holds the release for the shutdown's grace.
            within(runtime.shutdown()).await;
        }
        assert_eq!(
            store.inbox_store().interrupt_reads_for_test().1,
            before,
            "read on (dropped: {dropped})"
        );
    }
}

// The outcomes.

/// An outcome a boundary claimed for a turn whose task dies before it reads the answer is put back:
/// the claim is in the turn's ledger before the session answers.
#[tokio::test(start_paused = true)]
async fn an_outcome_claimed_for_a_turn_that_dies_before_it_reads_the_answer_is_put_back() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.open(&scripts, Serves::Held).await;
    let gate = CancellationToken::new();
    let mut turn = running(&install, &runtime, &scripts, vec![holding(&gate)]).await;
    let store = runtime.store_for_test();
    let task = meka_store::background::testing::task_fixture(&store, turn.id, "a long build").await;
    store
        .background_store()
        .finish_background_task(
            &task.id,
            TaskStatus::Completed,
            Some("it built".to_string()),
            None,
        )
        .await
        .expect("finished");

    turn.handle.abort_after_the_take_for_test();
    gate.cancel();
    next_end(&mut turn.events).await;
    let after = store
        .background_store()
        .background_task_by_id(&task.id)
        .await
        .expect("read")
        .expect("the task");
    assert!(after.delivered_at.is_none(), "{after:?}");
}
