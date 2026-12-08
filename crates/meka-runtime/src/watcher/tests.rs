//! The watcher and the sweep on the real engine: runtimes opened over a store file in a temporary
//! directory, two over one file standing in for two processes, a scripted provider for each
//! session, the store's clock following tokio's paused one. A test lets the paused clock run to
//! the next poll where the poll is its subject, and paces itself on an answer or an event
//! otherwise; a wait a deadlock would make endless is bounded by [`within`].

use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

use chrono::{DateTime, Utc};
use meka_base::{
    clock::Clock,
    config::{CliOverrides, Environment, ResolvedConfig},
    conversation::InboxClass,
    inbox::{InboxItem, InboxOrigin, InboxState},
    paths::Directories,
    schedule::{Gate, GatePredicate, GateProbe, Timing},
    task::TaskStatus,
    turn::TurnSource,
};
use meka_provider::mock::{MockEvent, MockProvider, MockStopReason, text_round};
use meka_store::SessionPatch;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::*;
use crate::{
    event::{Event, ReadFrom, TurnEvent},
    handle::{NewTurn, SettingChange, TurnInput, TurnOrigin, Undelivered},
    observer::{Observer, Subscription},
    process::{NewSession, RuntimeSettings, RuntimeSetup, WriteRow},
    prompt::ClientAnswers,
    stream::Sharing,
};

/// `[schedule].poll_interval` as the installation leaves it: every poller's.
const POLL: Duration = Duration::from_secs(10);

fn start_of_the_tests() -> DateTime<Utc> {
    "2030-01-01T00:00:00Z".parse().expect("a time")
}

/// `future`, which must end: under a paused clock the bound is reached only when nothing else can
/// run, which is a deadlock.
async fn within<T>(future: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(3600), future)
        .await
        .expect("the runtime does not wait forever")
}

/// Let `seconds` pass on the paused clock, and everything they bring run to its end.
async fn wait(seconds: u64) {
    tokio::time::sleep(Duration::from_secs(seconds)).await;
}

/// An installation in a temporary directory: one configured profile, the level `none` enabled
/// beside `read` and `workspace`, a store file, a working directory, and one clock for every
/// runtime opened over it, as processes on one machine share one.
struct Install {
    root: tempfile::TempDir,
    directories: Directories,
    clock: Clock,
}

const CONFIG: &str = "default_profile = \"test-profile\"\n\n[accounts.test]\nbackend = \
                      \"openai-chat-completions\"\nbase_url = \"http://127.0.0.1:9/\"\n\n\
                      [profiles.test-profile]\naccount = \"test\"\nmodel = \"test-model\"\n\n\
                      [permissions]\ndefault = \"read\"\nenabled = [\"none\", \"read\", \
                      \"workspace\"]\n";

/// Background runs on, as most tests want them.
const BACKGROUND_ON: &str = "\n[background]\nenabled = true\n";

impl Install {
    /// With background runs on.
    fn new() -> Self {
        Self::with(BACKGROUND_ON)
    }

    /// With `more` after [`CONFIG`] in `config.toml`.
    fn with(more: &str) -> Self {
        let root = tempfile::tempdir().expect("a temporary directory");
        let config = root.path().join("config");
        let data = root.path().join("data");
        std::fs::create_dir_all(&config).expect("the config directory");
        std::fs::create_dir_all(&data).expect("the data directory");
        std::fs::create_dir_all(root.path().join("work")).expect("the working directory");
        std::fs::write(config.join("config.toml"), format!("{CONFIG}{more}")).expect("config.toml");
        Self {
            directories: Directories::new(Some(config), Some(data)),
            root,
            clock: Clock::following_tokio_for_test(start_of_the_tests()),
        }
    }

    /// A runtime over this installation's store that serves `serves`, whose sessions run on
    /// `scripts`.
    async fn open(&self, scripts: &Arc<Scripts>, serves: Serves) -> Runtime {
        self.open_with(scripts, serves, settings()).await
    }

    async fn open_with(
        &self,
        scripts: &Arc<Scripts>,
        serves: Serves,
        settings: RuntimeSettings,
    ) -> Runtime {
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
            settings,
            providers: Some(scripts.factory()),
            tools: Vec::new(),
        })
        .await
        .expect("the runtime opens")
        .runtime
    }

    fn work(&self) -> PathBuf {
        self.root.path().join("work")
    }

    fn session(&self) -> NewSession {
        NewSession {
            level: Permission::Read,
            approvals: false,
            profile: None,
            project: None,
            directory: self.work(),
            roots: Vec::new(),
            run_roots: Vec::new(),
            readable_roots: Vec::new(),
            answers: ClientAnswers::default(),
            write_row: WriteRow::Now,
            token_id: None,
        }
    }
}

/// How the tests' runtimes run their sessions: never let go for idleness, no cap, items retried
/// for an hour.
fn settings() -> RuntimeSettings {
    RuntimeSettings {
        idle_release: None,
        delete_when_idle: false,
        max_concurrent_turns: None,
        inbox_retry_ceiling: Duration::from_secs(3600),
        reattach_grace: Duration::from_secs(30),
        shutdown_grace: Duration::from_secs(5),
        replay_events: 256,
        default_directory: None,
    }
}

/// One scripted provider a session, by the session's id, and how often each was asked for: once
/// for every opening that reached the engine's build.
#[derive(Default)]
struct Scripts {
    by_session: Mutex<HashMap<Option<Uuid>, Arc<MockProvider>>>,
    asked: Mutex<Vec<Option<Uuid>>>,
}

impl Scripts {
    fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// The script session `id` runs on once it is next opened.
    fn give(&self, id: Uuid, rounds: Vec<Vec<MockEvent>>) -> Arc<MockProvider> {
        let provider = Arc::new(MockProvider::from_rounds(rounds));
        meka_base::sync::lock(&self.by_session).insert(Some(id), Arc::clone(&provider));
        provider
    }

    /// How many openings of session `id` asked for its provider.
    fn asked_for(&self, id: Uuid) -> usize {
        meka_base::sync::lock(&self.asked)
            .iter()
            .filter(|asked| **asked == Some(id))
            .count()
    }

    fn factory(self: &Arc<Self>) -> meka_provider::ProviderFactory {
        let scripts = Arc::clone(self);
        Arc::new(move |session| {
            meka_base::sync::lock(&scripts.asked).push(session);
            let provider: Arc<dyn meka_provider::Provider> =
                meka_base::sync::lock(&scripts.by_session)
                    .entry(session)
                    .or_insert_with(|| Arc::new(MockProvider::from_rounds(Vec::new())))
                    .clone();
            provider
        })
    }
}

/// A session created in `runtime`, its row written, and let go again: stored and dormant.
async fn stored(install: &Install, runtime: &Runtime) -> Uuid {
    let handle = within(runtime.create(install.session()))
        .await
        .expect("the session is created");
    let id = handle.id().expect("its row is written");
    within(handle.release(Undelivered::Stay))
        .await
        .expect("released");
    id
}

/// Session `id`, made resident in `runtime` and open.
async fn resident(runtime: &Runtime, id: Uuid) -> SessionHandle {
    let handle = runtime.session(id);
    within(handle.status()).await.expect("it opens");
    handle
}

/// An item left for session `id` by a door that tells no watcher: another process, say.
async fn left(store: &Store, id: Uuid, body: &str) -> InboxItem {
    let item = meka_store::inbox::NewInboxItem::from_parts(
        id,
        InboxClass::Followup,
        None,
        body.to_string(),
    )
    .expect("an item");
    let enqueued = store.inbox_store().enqueue(item).await.expect("left");
    item_now(store, enqueued.id).await
}

/// Item `id` as the store has it now.
async fn item_now(store: &Store, id: Uuid) -> InboxItem {
    store
        .inbox_store()
        .get(id)
        .await
        .expect("read")
        .expect("the item")
}

/// Put item `id` off for a minute, counting an attempt, as a turn that failed on it does.
async fn put_off_for_a_minute(store: &Store, id: Uuid) {
    let not_before = store.clock().now() + chrono::Duration::seconds(60);
    store
        .inbox_store()
        .defer_pending_for_test(&[id], not_before, None)
        .await
        .expect("put off");
}

/// A fire of a schedule of session `id`'s, queued now by a door that tells no watcher.
async fn queued_fire(store: &Store, id: Uuid) -> QueuedFire {
    let now = store.clock().now();
    store
        .schedule_store()
        .queue_fire_for_test(id, "check the build", meka_base::inbox::Fire {
            schedule_id: Uuid::new_v4().to_string(),
            gate_output: None,
            occurrences: 1,
            due_at: now,
            fired_at: now,
        })
        .await
        .expect("a fire")
}

/// The watcher's own side, over `store`, as a process that serves `serves` runs it.
fn watching(store: &Store, serves: Serves) -> Watching {
    Watching {
        serves,
        store: store.clone(),
        stream: Arc::new(ProcessStream::new(store.clock(), 256)),
        inbox_retry_ceiling: Duration::from_secs(3600),
        item_error_text: None,
        outcomes: true,
        poll_interval: POLL,
    }
}

/// Whether `item` is as it was left: waiting, never tried, put off by nobody.
fn untouched(item: &InboxItem) -> bool {
    item.state() == InboxState::Pending && item.attempts == 0 && item.not_before.is_none()
}

/// A schedule on session `id`, every hour and due now, behind `gate` when one is given.
async fn due_schedule(store: &Store, id: Uuid, gate: Option<Gate>) -> Schedule {
    due_every(store, id, Duration::from_secs(3600), gate).await
}

/// A schedule on session `id`, every `period` and due now, behind `gate` when one is given.
async fn due_every(store: &Store, id: Uuid, period: Duration, gate: Option<Gate>) -> Schedule {
    let now = store.clock().now();
    let schedule = Schedule {
        attempts: 0,
        id: Uuid::new_v4().to_string(),
        session_id: id,
        timing: Timing::Every(period),
        prompt: "check the build".to_string(),
        gate,
        created_at: now,
        last_fired_at: None,
        next_fire_at: now,
    };
    store
        .schedule_store()
        .create_schedule(&schedule, usize::MAX)
        .await
        .expect("the schedule");
    schedule
}

/// Schedule `id` of session `session` as the store has it now.
async fn schedule_now(store: &Store, session: Uuid, id: &str) -> Schedule {
    store
        .schedule_store()
        .list_schedules(session)
        .await
        .expect("read")
        .into_iter()
        .find(|schedule| schedule.id == id)
        .expect("the schedule")
}

/// Whether nothing of `schedule` was spent: never claimed, never fired, its occurrence where it
/// was.
async fn unswept(store: &Store, schedule: &Schedule) -> bool {
    let now = schedule_now(store, schedule.session_id, &schedule.id).await;
    now.attempts == 0 && now.last_fired_at.is_none() && now.next_fire_at == schedule.next_fire_at
}

/// A gate that reads `path` in its session's directory with the real dispatcher, and fires the
/// first time it is read, having no baseline yet.
fn reading(path: &str) -> Gate {
    Gate {
        probe: GateProbe::Tool {
            name: "file_read".to_string(),
            arguments: serde_json::json!({ "path": path }),
        },
        predicate: GatePredicate::Changed,
        last_output: None,
        permission: Permission::Read,
    }
}

/// A finished background run of session `id`, whose outcome wakes a host.
async fn finished_outcome(store: &Store, id: Uuid) -> String {
    let task = meka_store::background::testing::task_fixture(store, id, "a long build").await;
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
    task.id
}

/// The turns `subscription` is told of starting, until the next one starts, with everything told
/// ahead of it.
async fn until_a_turn_starts(subscription: &mut Subscription) -> (Vec<Arc<Event>>, TurnSource) {
    let mut ahead = Vec::new();
    loop {
        let published = within(subscription.next())
            .await
            .expect("the subscription goes on");
        if let Event::Turn(TurnEvent::Started(opening)) = &*published.event {
            return (ahead, opening.source);
        }
        ahead.push(published.event);
    }
}

/// The end of the next turn `subscription` is told of.
async fn next_end(subscription: &mut Subscription) {
    loop {
        let published = within(subscription.next())
            .await
            .expect("the subscription goes on");
        if matches!(&*published.event, Event::Turn(TurnEvent::Ended(_))) {
            return;
        }
    }
}

/// A round that streams the start of a reply and holds the rest until `gate`.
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

fn says(words: &str) -> NewTurn {
    NewTurn {
        input: TurnInput::words(words.to_string(), Vec::new()).expect("words"),
        origin: TurnOrigin::Person,
        if_unanswered: meka_base::conversation::PromptRetention::Keep,
        held: false,
    }
}

// What opens a turn on a session resident here.

/// An item another door left, a message or a fire, is found by the poll and opens a turn on an
/// idle session resident here: told nothing, the session reads nothing until then.
#[tokio::test(start_paused = true)]
async fn work_another_door_left_opens_a_turn_on_an_idle_resident_session_at_the_next_poll() {
    for fire in [false, true] {
        let install = Install::new();
        let scripts = Scripts::new();
        let runtime = install.open(&scripts, Serves::Held).await;
        let store = runtime.store_for_test();
        let id = stored(&install, &runtime).await;
        let provider = scripts.give(id, vec![text_round("read")]);
        let handle = resident(&runtime, id).await;
        let mut events = within(handle.attach(Observer::default()))
            .await
            .expect("attached");
        if fire {
            let now = store.clock().now();
            store
                .schedule_store()
                .queue_fire_for_test(id, "check the build", meka_base::inbox::Fire {
                    schedule_id: Uuid::new_v4().to_string(),
                    gate_output: None,
                    occurrences: 1,
                    due_at: now,
                    fired_at: now,
                })
                .await
                .expect("a fire");
        } else {
            left(&store, id, "a message").await;
        }
        within(handle.status()).await.expect("serves");
        assert!(provider.streams().is_empty(), "nothing told the session");

        wait(POLL.as_secs() + 1).await;
        let (_, source) = until_a_turn_starts(&mut events).await;
        let expected = if fire {
            TurnSource::Schedule
        } else {
            TurnSource::Inbox
        };
        assert_eq!(source, expected);
        within(provider.streams_reach(1)).await;
    }
}

/// An item this process left and told the watcher of opens a turn at once, not at the next poll.
#[tokio::test(start_paused = true)]
async fn an_item_told_to_the_watcher_opens_a_turn_before_the_next_poll() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.open(&scripts, Serves::Held).await;
    let store = runtime.store_for_test();
    let id = stored(&install, &runtime).await;
    let provider = scripts.give(id, vec![text_round("read")]);
    resident(&runtime, id).await;
    left(&store, id, "a message").await;

    let told = Instant::now();
    runtime.tell(id, Waiting::Item);
    within(provider.streams_reach(1)).await;
    assert!(
        told.elapsed() < POLL,
        "opened by the poll: {:?}",
        told.elapsed()
    );
}

/// A due schedule's fire is queued by the sweep, told to its session as an item that arrived, and
/// then opens a turn: a reader sees the fire ahead of the turn it opens.
#[tokio::test(start_paused = true)]
async fn a_due_schedule_s_fire_is_told_ahead_of_the_turn_it_opens() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.open(&scripts, Serves::Held).await;
    let store = runtime.store_for_test();
    let id = stored(&install, &runtime).await;
    let provider = scripts.give(id, vec![text_round("checked")]);
    let handle = resident(&runtime, id).await;
    let mut events = within(handle.attach(Observer::default()))
        .await
        .expect("attached");
    let schedule = due_schedule(&store, id, None).await;

    wait(POLL.as_secs() + 1).await;
    let (ahead, source) = until_a_turn_starts(&mut events).await;
    assert_eq!(source, TurnSource::Schedule);
    assert!(
        ahead.iter().any(|event| matches!(&**event,
            Event::Inbox(change) if change.was.is_none()
                && change.item.state() == InboxState::Pending
                && matches!(&change.item.origin,
                    InboxOrigin::Fire(fire) if fire.schedule_id == schedule.id))),
        "the fire is told ahead of the turn: {ahead:?}"
    );
    within(provider.streams_reach(1)).await;
}

/// A fire the store's poll hands its session ahead of the message that says it was queued is told
/// all the same, by the session as it takes it, ahead of the turn it opens; the message that
/// follows tells it no second time.
#[tokio::test(start_paused = true)]
async fn a_fire_the_poll_finds_ahead_of_its_message_is_told_once_ahead_of_its_turn() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.open(&scripts, Serves::Held).await;
    let store = runtime.store_for_test();
    let id = stored(&install, &runtime).await;
    let provider = scripts.give(id, vec![text_round("checked")]);
    let handle = resident(&runtime, id).await;
    let mut events = within(handle.attach(Observer::default()))
        .await
        .expect("attached");
    let mut process = runtime.subscribe(ReadFrom::Now);
    let fire = queued_fire(&store, id).await;

    wait(POLL.as_secs() + 1).await;
    let (ahead, source) = until_a_turn_starts(&mut events).await;
    assert_eq!(source, TurnSource::Schedule);
    assert!(
        ahead.iter().any(|event| matches!(&**event,
            Event::Inbox(change) if change.was.is_none() && change.item.id == fire.item_id)),
        "the fire is told ahead of the turn: {ahead:?}"
    );

    within(handle.arrived(fire.item_id)).await.expect("settled");
    within(provider.streams_reach(1)).await;
    assert_eq!(
        changes_of(&mut process, fire.item_id, |change| {
            change.item.state() == InboxState::Delivered
        })
        .await
        .iter()
        .filter(|(was, ..)| was.is_none())
        .count(),
        1,
        "arrived once"
    );
}

/// A fire told to a session resident here opens its turn at once, not at the next poll.
#[tokio::test(start_paused = true)]
async fn a_fire_told_to_the_watcher_opens_a_turn_before_the_next_poll() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.open(&scripts, Serves::Held).await;
    let store = runtime.store_for_test();
    let id = stored(&install, &runtime).await;
    let provider = scripts.give(id, vec![text_round("checked")]);
    resident(&runtime, id).await;
    let fire = queued_fire(&store, id).await;

    let told = Instant::now();
    runtime.tell(id, Waiting::Fire(fire));
    within(provider.streams_reach(1)).await;
    assert!(
        told.elapsed() < POLL,
        "opened by the poll: {:?}",
        told.elapsed()
    );
}

/// A second occurrence that joins its schedule's fire still waiting, its session busy, is told with
/// the id of the fire it took the place of.
#[tokio::test(start_paused = true)]
async fn a_fire_that_joins_one_still_waiting_is_told_with_the_id_it_replaces() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.open(&scripts, Serves::Held).await;
    let store = runtime.store_for_test();
    let id = stored(&install, &runtime).await;
    let gate = CancellationToken::new();
    let provider = scripts.give(id, vec![holding(&gate)]);
    let handle = resident(&runtime, id).await;
    let mut events = within(handle.attach(Observer::default()))
        .await
        .expect("attached");
    within(handle.start(says("hold"))).await.expect("admitted");
    within(provider.streams_reach(1)).await;
    due_every(&store, id, POLL, None).await;

    wait(2 * POLL.as_secs() + 1).await;
    within(handle.status()).await.expect("serves");
    let mut arrived = Vec::new();
    while let Some(Some(published)) = futures::FutureExt::now_or_never(events.next()) {
        if let Event::Inbox(change) = &*published.event
            && change.was.is_none()
        {
            arrived.push(change.clone());
        }
    }
    assert_eq!(arrived.len(), 2, "{arrived:?}");
    assert_eq!(arrived[0].replaces, None, "{arrived:?}");
    assert_eq!(arrived[1].replaces, Some(arrived[0].item.id), "{arrived:?}");
    gate.cancel();
}

/// A fire no longer waiting by the time its session reads that it arrived, taken back meanwhile,
/// is not told as one that arrived.
#[tokio::test(start_paused = true)]
async fn a_fire_taken_back_before_its_session_reads_of_it_is_not_told() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.open(&scripts, Serves::Held).await;
    let store = runtime.store_for_test();
    let id = stored(&install, &runtime).await;
    let handle = resident(&runtime, id).await;
    let mut events = within(handle.attach(Observer::default()))
        .await
        .expect("attached");
    within(events.next()).await.expect("the snapshot");
    due_schedule(&store, id, None).await;
    let go_on = handle.stall_for_test();

    wait(POLL.as_secs() + 1).await;
    let fire = store
        .inbox_store()
        .list_open(id)
        .await
        .expect("read")
        .into_iter()
        .next()
        .expect("the fire is queued");
    store
        .inbox_store()
        .withdraw(fire.id, None, None)
        .await
        .expect("taken back");
    drop(go_on);
    within(handle.status()).await.expect("serves");
    let mut told = Vec::new();
    while let Some(Some(published)) = futures::FutureExt::now_or_never(events.next()) {
        told.push(published.event);
    }
    assert!(
        !told
            .iter()
            .any(|event| matches!(&**event, Event::Inbox(change) if change.was.is_none())),
        "{told:?}"
    );
}

/// A finished background run's outcome is found by the poll and opens a turn on an idle session
/// resident here.
#[tokio::test(start_paused = true)]
async fn an_outcome_opens_a_turn_on_an_idle_resident_session_at_the_next_poll() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.open(&scripts, Serves::Held).await;
    let store = runtime.store_for_test();
    let id = stored(&install, &runtime).await;
    let provider = scripts.give(id, vec![text_round("noted")]);
    let handle = resident(&runtime, id).await;
    let mut events = within(handle.attach(Observer::default()))
        .await
        .expect("attached");
    finished_outcome(&store, id).await;

    wait(POLL.as_secs() + 1).await;
    let (_, source) = until_a_turn_starts(&mut events).await;
    assert_eq!(source, TurnSource::Background);
    within(provider.streams_reach(1)).await;
}

/// With `[background].enabled` off, an outcome that would wake a host opens no turn.
#[tokio::test(start_paused = true)]
async fn with_background_runs_off_an_outcome_opens_no_turn() {
    let install = Install::with("\n[background]\nenabled = false\n");
    let scripts = Scripts::new();
    let runtime = install.open(&scripts, Serves::Held).await;
    let store = runtime.store_for_test();
    let id = stored(&install, &runtime).await;
    let provider = scripts.give(id, vec![text_round("noted")]);
    resident(&runtime, id).await;
    finished_outcome(&store, id).await;

    wait(3 * POLL.as_secs() + 1).await;
    assert!(provider.streams().is_empty(), "a turn was opened");
}

// Which sessions, by what the process serves.

/// An item for a dormant session opens it, then a turn on it, in a process that serves the
/// sessions nobody holds, and leaves it dormant and the item untouched in one that serves those
/// it holds.
#[tokio::test(start_paused = true)]
async fn an_item_for_a_dormant_session_opens_it_under_unheld_and_not_under_held() {
    for serves in [Serves::Unheld, Serves::Held] {
        let install = Install::new();
        let scripts = Scripts::new();
        let runtime = install.open(&scripts, serves).await;
        let store = runtime.store_for_test();
        let id = stored(&install, &runtime).await;
        let provider = scripts.give(id, vec![text_round("read")]);
        let item = left(&store, id, "a message").await;

        wait(POLL.as_secs() + 1).await;
        if serves == Serves::Unheld {
            within(provider.streams_reach(1)).await;
            assert!(runtime.lookup(id).is_some(), "resident here now");
        } else {
            assert!(!runtime.is_registered(id), "{serves:?} opened it");
            assert_eq!(scripts.asked_for(id), 0);
            assert!(untouched(&item_now(&store, item.id).await));
        }
    }
}

/// A dormant session whose row records no working directory is opened for its item in the
/// process's default directory.
#[tokio::test(start_paused = true)]
async fn a_session_whose_row_records_no_directory_opens_in_the_process_s_default_directory() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install
        .open_with(&scripts, Serves::Unheld, RuntimeSettings {
            default_directory: Some(install.work()),
            ..settings()
        })
        .await;
    let store = runtime.store_for_test();
    let id = store
        .create_session(None, "test-profile")
        .await
        .expect("a row that records no directory");
    let provider = scripts.give(id, vec![text_round("read")]);
    left(&store, id, "a message").await;

    wait(POLL.as_secs() + 1).await;
    within(provider.streams_reach(1)).await;
    let (_, live) = runtime.lookup(id).expect("resident here now");
    assert_eq!(live.settings.expect("open").directory, install.work());
}

/// A session that is not resident here is opened only for work that is due now: an item told for
/// a dormant session, put off for a retry, opens nothing, and the poll opens the session once the
/// item is due.
#[tokio::test(start_paused = true)]
async fn an_item_told_for_a_dormant_session_opens_it_only_once_it_is_due() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.open(&scripts, Serves::Unheld).await;
    let store = runtime.store_for_test();
    let id = stored(&install, &runtime).await;
    let provider = scripts.give(id, vec![text_round("read")]);
    let item = left(&store, id, "a message").await;
    put_off_for_a_minute(&store, item.id).await;

    runtime.tell(id, Waiting::Item);
    wait(1).await;
    assert!(!runtime.is_registered(id), "opened for an item not due");
    assert_eq!(scripts.asked_for(id), 0);
    assert!(provider.streams().is_empty());

    wait(61).await;
    within(provider.streams_reach(1)).await;
}

/// The same for a fire told for a dormant session, put off for a retry.
#[tokio::test(start_paused = true)]
async fn a_fire_told_for_a_dormant_session_opens_it_only_once_it_is_due() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.open(&scripts, Serves::Unheld).await;
    let store = runtime.store_for_test();
    let id = stored(&install, &runtime).await;
    let provider = scripts.give(id, vec![text_round("checked")]);
    let fire = queued_fire(&store, id).await;
    put_off_for_a_minute(&store, fire.item_id).await;

    runtime.tell(id, Waiting::Fire(fire));
    wait(1).await;
    assert!(!runtime.is_registered(id), "opened for a fire not due");
    assert_eq!(scripts.asked_for(id), 0);
    assert!(provider.streams().is_empty());

    wait(61).await;
    within(provider.streams_reach(1)).await;
}

/// The process stream's changes of inbox item `item` up to the first that `until` takes, waited
/// for, then whatever else it holds now: each as the state it was in, the state it is in, and how
/// many attempts it counts.
async fn changes_of(
    process: &mut crate::stream::ProcessSubscription,
    item: Uuid,
    until: impl Fn(&InboxChange) -> bool,
) -> Vec<(Option<InboxState>, InboxState, u32)> {
    let mut seen = Vec::new();
    let mut waiting = true;
    loop {
        let published = if waiting {
            within(process.next()).await
        } else {
            futures::FutureExt::now_or_never(process.next()).flatten()
        };
        let Some(published) = published else {
            return seen;
        };
        if let ProcessEvent::Inbox { change, .. } = &*published.event
            && change.item.id == item
        {
            seen.push((change.was, change.item.state(), change.item.attempts));
            waiting = waiting && !until(change);
        }
    }
}

/// A fire for a dormant session that cannot be opened, for a reason of its own, is told on the
/// process stream as arrived, then as put off, each once; a fire for a session that opens is told
/// once, by the session.
#[tokio::test(start_paused = true)]
async fn a_fire_is_told_arrived_once_whether_or_not_its_session_opens() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.open(&scripts, Serves::Unheld).await;
    let store = runtime.store_for_test();
    let unopened = store
        .create_session(None, "test-profile")
        .await
        .expect("a row that records no directory");
    let mut process = runtime.subscribe(ReadFrom::Now);
    let fire = queued_fire(&store, unopened).await;
    runtime.tell(unopened, Waiting::Fire(fire));
    assert_eq!(
        changes_of(&mut process, fire.item_id, |change| change.item.attempts
            > 0)
        .await,
        [
            (None, InboxState::Pending, 0),
            (Some(InboxState::Pending), InboxState::Pending, 1)
        ],
        "arrived, then put off"
    );

    let opened = stored(&install, &runtime).await;
    scripts.give(opened, vec![text_round("checked")]);
    let fire = queued_fire(&store, opened).await;
    runtime.tell(opened, Waiting::Fire(fire));
    assert_eq!(
        changes_of(&mut process, fire.item_id, |change| {
            change.item.state() == InboxState::Delivered
        })
        .await
        .iter()
        .filter(|(was, ..)| was.is_none())
        .count(),
        1,
        "arrived once"
    );
}

/// A fire for a session resident here is told as arrived once, by the session it is handed to.
#[tokio::test(start_paused = true)]
async fn a_fire_for_a_session_resident_here_is_told_arrived_once() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.open(&scripts, Serves::Unheld).await;
    let store = runtime.store_for_test();
    let id = stored(&install, &runtime).await;
    let _handle = resident(&runtime, id).await;
    scripts.give(id, vec![text_round("checked")]);
    let mut process = runtime.subscribe(ReadFrom::Now);

    let fire = queued_fire(&store, id).await;
    runtime.tell(id, Waiting::Fire(fire));
    assert_eq!(
        changes_of(&mut process, fire.item_id, |change| {
            change.item.state() == InboxState::Delivered
        })
        .await
        .iter()
        .filter(|(was, ..)| was.is_none())
        .count(),
        1,
        "arrived once"
    );
}

/// A fire handed to a session resident here that closes before it serves it is told as arrived
/// once all the same: the watcher tells what the session could not.
#[tokio::test(start_paused = true)]
async fn a_fire_handed_to_a_session_that_closes_before_serving_it_is_told_arrived_once() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.open(&scripts, Serves::Held).await;
    let store = runtime.store_for_test();
    let id = stored(&install, &runtime).await;
    let handle = resident(&runtime, id).await;
    let mut process = runtime.subscribe(ReadFrom::Now);
    // The release is ahead of the fire in its mailbox, and the session serves neither yet.
    let go_on = handle.stall_for_test();
    let released = handle.release(Undelivered::Stay);
    let fire = queued_fire(&store, id).await;
    runtime.tell(id, Waiting::Fire(fire));
    // Until the watcher has handed the fire to the session, the only thing that can run.
    wait(1).await;
    drop(go_on);
    within(released).await.expect("released");
    wait(1).await;
    let mut arrivals = 0;
    while let Some(Some(published)) = futures::FutureExt::now_or_never(process.next()) {
        if let ProcessEvent::Inbox { change, .. } = &*published.event
            && change.item.id == fire.item_id
            && change.was.is_none()
        {
            arrivals += 1;
        }
    }
    assert_eq!(arrivals, 1, "arrived once");
}

/// The fire of `schedule`'s next occurrence, queued as the sweep queues it, by a door that tells no
/// watcher: one joins the fire of the schedule still waiting.
async fn fired(store: &Store, schedule: &Schedule) -> QueuedFire {
    let now = store.clock().now();
    let due_at = schedule.next_fire_at;
    let schedules = store.schedule_store();
    assert!(
        schedules
            .claim_occurrence(
                &schedule.id,
                due_at,
                "test",
                now,
                now + chrono::Duration::hours(1)
            )
            .await
            .expect("claimed")
    );
    let fire = meka_base::inbox::Fire {
        schedule_id: schedule.id.clone(),
        gate_output: None,
        occurrences: 1,
        due_at,
        fired_at: now,
    };
    match schedules
        .queue_fire(
            schedule,
            "test",
            Some(due_at + chrono::Duration::hours(1)),
            None,
            fire,
        )
        .await
        .expect("queued")
    {
        meka_store::schedule::ClaimClosed::Yes(queued) => queued,
        closed => panic!("not queued: {closed:?}"),
    }
}

/// How many times the process stream tells inbox item `item` as arrived, read until the first is
/// told and then without waiting, with the waiting fire it said it replaced.
async fn arrivals_of(
    process: &mut crate::stream::ProcessSubscription,
    item: Uuid,
) -> Vec<(Sharing, Option<Uuid>)> {
    let arrived = |published: &crate::event::Published<ProcessEvent>| match &*published.event {
        ProcessEvent::Inbox { change, whose, .. }
            if change.item.id == item && change.was.is_none() =>
        {
            Some((*whose, change.replaces))
        }
        _ => None,
    };
    let mut told = Vec::new();
    loop {
        let published = within(process.next()).await.expect("the stream goes on");
        if let Some(arrival) = arrived(&published) {
            told.push(arrival);
            break;
        }
    }
    while let Some(Some(published)) = futures::FutureExt::now_or_never(process.next()) {
        told.extend(arrived(&published));
    }
    told
}

/// A fire that joins one waiting out a retry on a dormant session opens nothing, and is told as
/// arrived once, naming the fire it replaces.
#[tokio::test(start_paused = true)]
async fn a_fire_that_joins_one_put_off_is_told_arrived_once_and_opens_nothing() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.open(&scripts, Serves::Unheld).await;
    let store = runtime.store_for_test();
    let id = stored(&install, &runtime).await;
    let schedule = due_every(&store, id, Duration::from_secs(3600), None).await;
    let first = fired(&store, &schedule).await;
    put_off_for_a_minute(&store, first.item_id).await;
    let second = fired(&store, &schedule_now(&store, id, &schedule.id).await).await;
    assert_eq!(second.replaces, Some(first.item_id), "it joined the first");
    let mut process = runtime.subscribe(ReadFrom::Now);

    runtime.tell(id, Waiting::Fire(second));
    assert_eq!(arrivals_of(&mut process, second.item_id).await, [(
        Sharing::Root,
        Some(first.item_id)
    )]);
    assert!(!runtime.is_registered(id), "opened for a fire not due");
}

/// A fire handed to no session that is gone under its id by then, an occurrence having joined it
/// under another, leaves no note of the id that is gone; the fire is told under the id it has.
#[tokio::test(start_paused = true)]
async fn a_fire_gone_under_its_id_before_the_watcher_tells_it_leaves_no_note() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.open(&scripts, Serves::Unheld).await;
    let store = runtime.store_for_test();
    let id = stored(&install, &runtime).await;
    let schedule = due_every(&store, id, Duration::from_secs(3600), None).await;
    let first = fired(&store, &schedule).await;
    put_off_for_a_minute(&store, first.item_id).await;
    let second = fired(&store, &schedule_now(&store, id, &schedule.id).await).await;
    assert_eq!(second.replaces, Some(first.item_id), "it joined the first");
    let mut process = runtime.subscribe(ReadFrom::Now);

    runtime.tell(id, Waiting::Fire(first));
    runtime.tell(id, Waiting::Fire(second));
    assert_eq!(arrivals_of(&mut process, second.item_id).await, [(
        Sharing::Root,
        Some(first.item_id)
    )]);
    assert_eq!(
        store.scheduler_memory().take_untold_fire(first.item_id),
        None,
        "no note is left of the id that is gone"
    );
}

/// A fire for a session another process holds is told as arrived once, and nothing of its items
/// is written; so is one for a sub-agent's session, whose opening is refused as not drivable.
#[tokio::test(start_paused = true)]
async fn a_fire_for_a_session_this_process_cannot_hold_is_told_arrived_once_and_writes_nothing() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.open(&scripts, Serves::Unheld).await;
    let other = install.open(&scripts, Serves::Nothing).await;
    let store = runtime.store_for_test();
    let held = stored(&install, &runtime).await;
    resident(&other, held).await;
    let parent = stored(&install, &runtime).await;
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
    let mut process = runtime.subscribe(ReadFrom::Now);

    for (session, whose) in [(held, Sharing::Root), (child, Sharing::Child)] {
        let fire = queued_fire(&store, session).await;
        runtime.tell(session, Waiting::Fire(fire));
        assert_eq!(arrivals_of(&mut process, fire.item_id).await, [(
            whose, None
        )]);
        assert!(untouched(&item_now(&store, fire.item_id).await));
    }
}

/// A background outcome never opens a dormant session, told directly or found: it waits for the
/// session's next opening.
#[tokio::test(start_paused = true)]
async fn an_outcome_never_opens_a_dormant_session() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.open(&scripts, Serves::Unheld).await;
    let store = runtime.store_for_test();
    let id = stored(&install, &runtime).await;
    let outcome = finished_outcome(&store, id).await;

    runtime.tell(id, Waiting::Outcome);
    wait(POLL.as_secs() + 1).await;
    assert!(!runtime.is_registered(id), "opened for an outcome");
    assert_eq!(scripts.asked_for(id), 0);
    let task = store
        .background_store()
        .background_task_by_id(&outcome)
        .await
        .expect("read")
        .expect("the task");
    assert!(task.delivered_at.is_none(), "{task:?}");
}

/// An outcome told for a dormant session opens it no more when an item of its is due as well: the
/// item opens the session at the next poll, the outcome never.
#[tokio::test(start_paused = true)]
async fn an_outcome_told_for_a_dormant_session_with_an_item_due_opens_it_only_at_the_poll() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.open(&scripts, Serves::Unheld).await;
    let store = runtime.store_for_test();
    let id = stored(&install, &runtime).await;
    let provider = scripts.give(id, vec![text_round("read")]);
    finished_outcome(&store, id).await;
    left(&store, id, "a message").await;

    runtime.tell(id, Waiting::Outcome);
    wait(1).await;
    assert!(!runtime.is_registered(id), "opened for an outcome");
    assert_eq!(scripts.asked_for(id), 0);

    wait(POLL.as_secs()).await;
    within(provider.streams_reach(1)).await;
}

/// A process that serves nothing has no watcher and no sweep: an item left for a session resident
/// here opens nothing, and a due schedule is not touched.
#[tokio::test(start_paused = true)]
async fn a_process_that_serves_nothing_wakes_nothing_and_sweeps_nothing() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.open(&scripts, Serves::Nothing).await;
    let store = runtime.store_for_test();
    let id = stored(&install, &runtime).await;
    let provider = scripts.give(id, vec![text_round("read")]);
    resident(&runtime, id).await;
    let item = left(&store, id, "a message").await;
    let schedule = due_schedule(&store, id, None).await;

    runtime.tell(id, Waiting::Item);
    wait(POLL.as_secs() + 1).await;
    assert!(provider.streams().is_empty(), "a turn was opened");
    assert!(untouched(&item_now(&store, item.id).await));
    assert!(unswept(&store, &schedule).await, "the schedule was swept");
}

/// A sub-agent's session is its parent's to drive: one with an item is not opened, and nothing of
/// it is written, told directly or found.
#[tokio::test(start_paused = true)]
async fn a_sub_agent_s_session_with_an_item_is_left_alone() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.open(&scripts, Serves::Unheld).await;
    let store = runtime.store_for_test();
    let parent = stored(&install, &runtime).await;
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
    let item = left(&store, child, "from the parent").await;

    runtime.tell(child, Waiting::Item);
    wait(POLL.as_secs() + 1).await;
    assert!(!runtime.is_registered(child), "the child was opened");
    assert!(untouched(&item_now(&store, item.id).await));
}

/// Work a second runtime on the same store file queued is found by the poll: a session nobody
/// holds is opened here and runs a turn. A session the second runtime holds is that process's:
/// skipped at every pass, with nothing of it written.
#[tokio::test(start_paused = true)]
async fn work_another_runtime_queued_is_found_and_a_session_it_holds_is_skipped_untouched() {
    let install = Install::new();
    let scripts = Scripts::new();
    let here = install.open(&scripts, Serves::Unheld).await;
    let other = install.open(&scripts, Serves::Nothing).await;
    let dormant = stored(&install, &here).await;
    let held = stored(&install, &here).await;
    let provider = scripts.give(dormant, vec![text_round("read")]);
    resident(&other, held).await;
    let theirs = other.store_for_test();
    left(&theirs, dormant, "for anyone").await;
    let kept = left(&theirs, held, "for its holder").await;

    here.tell(held, Waiting::Item);
    wait(3 * POLL.as_secs() + 1).await;
    within(provider.streams_reach(1)).await;
    assert!(
        !here.is_registered(held),
        "a session held elsewhere was opened"
    );
    let store = here.store_for_test();
    assert!(untouched(&item_now(&store, kept.id).await));
    assert!(other.lookup(held).is_some(), "its holder still holds it");
}

/// A session resident here is asked of the registry before any lock is probed: a probe of its
/// lock, which this process holds, would take it for another's. Its item opens a turn, and its
/// schedule is swept, in a process that serves the sessions nobody holds.
#[tokio::test(start_paused = true)]
async fn a_session_resident_here_is_found_in_the_registry_before_its_lock_is_probed() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.open(&scripts, Serves::Unheld).await;
    let store = runtime.store_for_test();
    let with_an_item = stored(&install, &runtime).await;
    let scheduled = stored(&install, &runtime).await;
    let provider = scripts.give(with_an_item, vec![text_round("read")]);
    scripts.give(scheduled, vec![text_round("checked")]);
    resident(&runtime, with_an_item).await;
    resident(&runtime, scheduled).await;
    left(&store, with_an_item, "a message").await;
    let schedule = due_schedule(&store, scheduled, None).await;

    wait(POLL.as_secs() + 1).await;
    tokio::time::timeout(Duration::from_secs(60), provider.streams_reach(1))
        .await
        .expect("the item opened a turn");
    let swept = schedule_now(&store, scheduled, &schedule.id).await;
    assert!(swept.last_fired_at.is_some(), "not swept: {swept:?}");
}

/// A session resident here with a turn in flight is still this process's own, in a process that
/// serves the sessions nobody holds: its due schedule is swept while the turn runs and its fire
/// handed to it, told on its own feed, where a probe of its lock, which this process holds, would
/// take it for another's.
#[tokio::test(start_paused = true)]
async fn a_session_resident_here_with_a_turn_in_flight_is_still_this_process_s_own() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.open(&scripts, Serves::Unheld).await;
    let store = runtime.store_for_test();
    let id = stored(&install, &runtime).await;
    let gate = CancellationToken::new();
    let provider = scripts.give(id, vec![holding(&gate)]);
    let handle = resident(&runtime, id).await;
    let mut events = within(handle.attach(Observer::default()))
        .await
        .expect("attached");
    within(handle.start(says("hold"))).await.expect("admitted");
    within(provider.streams_reach(1)).await;
    let schedule = due_schedule(&store, id, None).await;

    wait(POLL.as_secs() + 1).await;
    within(handle.status()).await.expect("serves");
    let (_, live) = runtime.lookup(id).expect("resident here");
    assert!(live.turn.is_some(), "the turn is still in flight");
    let swept = schedule_now(&store, id, &schedule.id).await;
    assert!(
        swept.last_fired_at.is_some(),
        "not swept while its turn runs: {swept:?}"
    );
    let mut handed = Vec::new();
    while let Some(Some(published)) = futures::FutureExt::now_or_never(events.next()) {
        if let Event::Inbox(change) = &*published.event
            && change.was.is_none()
            && matches!(&change.item.origin,
                InboxOrigin::Fire(fire) if fire.schedule_id == schedule.id)
        {
            handed.push(change.item.id);
        }
    }
    assert_eq!(
        handed.len(),
        1,
        "the fire is handed to the session while its turn runs: {handed:?}"
    );
    gate.cancel();
}

/// A session this process may hold the lock of, registered here in whatever phase, is declined
/// without its lock being probed, in a process that serves the sessions nobody holds: while a
/// dormant edit's claim on it is in flight, here a withdrawal, which takes no lock, neither the
/// item due for it opens it, told or found, nor its due schedule is taken, though its lock is
/// free. Once the claim has ended, both are.
#[tokio::test(start_paused = true)]
async fn a_session_registered_here_in_any_phase_is_declined_without_its_lock_being_probed() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.open(&scripts, Serves::Unheld).await;
    let store = runtime.store_for_test();
    let id = stored(&install, &runtime).await;
    let provider = scripts.give(id, vec![text_round("read"), text_round("checked")]);
    let taken_back = left(&store, id, "never mind").await;
    let item = left(&store, id, "a message").await;
    let schedule = due_schedule(&store, id, None).await;
    let (there, go_on) = runtime.catalog().hold_dormant_edit_for_test(id);
    let withdrawing = runtime.catalog().withdraw(id, taken_back.id);
    within(there).await.expect("held before its write");
    assert!(
        store.lock_session(id).is_ok(),
        "the withdrawal holds no lock: only the registry declines the session"
    );

    runtime.tell(id, Waiting::Item);
    wait(POLL.as_secs() + 1).await;
    assert_eq!(
        runtime.registered_for_test(),
        1,
        "an opening was started behind the claim: the lock of a session registered here was probed"
    );
    assert!(untouched(&item_now(&store, item.id).await));
    assert!(
        unswept(&store, &schedule).await,
        "the schedule of a session registered here was taken"
    );

    drop(go_on);
    within(withdrawing).await.expect("taken back");
    wait(2 * POLL.as_secs() + 1).await;
    within(provider.streams_reach(1)).await;
    let swept = schedule_now(&store, id, &schedule.id).await;
    assert!(
        swept.last_fired_at.is_some(),
        "not swept once the claim ended: {swept:?}"
    );
}

// A session that cannot be opened.

/// A dormant session whose opening is refused for a reason of its own, a profile the
/// configuration lost, has its items put off by the longest wait, counting the attempt, and is not
/// opened again until they are due; past the ceiling they are given up on.
#[tokio::test(start_paused = true)]
async fn a_dormant_session_that_cannot_be_opened_has_its_items_put_off_then_given_up() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install
        .open_with(&scripts, Serves::Unheld, RuntimeSettings {
            inbox_retry_ceiling: Duration::from_secs(7 * 60),
            ..settings()
        })
        .await;
    let store = runtime.store_for_test();
    let id = stored(&install, &runtime).await;
    store
        .update_session(id, SessionPatch {
            profile: Some("gone".to_string()),
            ..SessionPatch::default()
        })
        .await
        .expect("moved");
    let item = left(&store, id, "a message").await;

    wait(POLL.as_secs() + 1).await;
    assert_eq!(scripts.asked_for(id), 1, "one opening");
    let put_off = item_now(&store, item.id).await;
    assert_eq!(put_off.state(), InboxState::Pending, "{put_off:?}");
    assert_eq!(put_off.attempts, 1, "{put_off:?}");
    assert!(
        put_off
            .not_before
            .is_some_and(|at| at > store.clock().now() + chrono::Duration::minutes(4)),
        "{put_off:?}"
    );
    assert!(!runtime.is_registered(id));

    wait(4 * 60).await;
    assert_eq!(scripts.asked_for(id), 1, "opened again at a pass");

    wait(70).await;
    assert_eq!(
        scripts.asked_for(id),
        2,
        "opened again once its items were due"
    );
    let given_up = item_now(&store, item.id).await;
    assert_eq!(given_up.state(), InboxState::Withdrawn, "{given_up:?}");
}

/// What an opening's refusal leaves of the session's due items: one held elsewhere, a sub-agent's,
/// one let go meanwhile and a process that is leaving leave them as they are; any other refusal
/// puts them off and counts the attempt.
#[tokio::test(start_paused = true)]
async fn an_opening_s_refusal_puts_items_off_only_for_a_reason_of_the_session_s_own() {
    for (refused, puts_off) in [
        (MekaError::SessionLocked(Uuid::nil()), false),
        (
            MekaError::SessionNotDrivable("a sub-agent".to_string()),
            false,
        ),
        (MekaError::SessionClosed, false),
        (MekaError::Leaving, false),
        (
            MekaError::Database("the row cannot be read".to_string()),
            true,
        ),
        (MekaError::Usage("no working directory".to_string()), true),
    ] {
        let store =
            Store::with_clock_for_test(Clock::following_tokio_for_test(start_of_the_tests())).await;
        let id = meka_store::testing::plain_session(&store, "hello").await;
        let item = left(&store, id, "a message").await;
        let said = refused.to_string();

        watching(&store, Serves::Unheld)
            .opened(id, None, Err(refused))
            .await;
        let after = item_now(&store, item.id).await;
        assert_eq!(after.attempts, u32::from(puts_off), "{said}: {after:?}");
        assert_eq!(untouched(&after), !puts_off, "{said}: {after:?}");
    }
}

/// The lock is probed ahead of an opening: a session another runtime holds starts no opening
/// here, and nothing of it is registered.
#[tokio::test(start_paused = true)]
async fn a_session_another_runtime_holds_starts_no_opening() {
    let install = Install::new();
    let scripts = Scripts::new();
    let here = install.open(&scripts, Serves::Unheld).await;
    let other = install.open(&scripts, Serves::Nothing).await;
    let id = stored(&install, &here).await;
    resident(&other, id).await;

    let mut openings = Openings::new();
    watching(&here.store_for_test(), Serves::Unheld).serve(&here, id, Waiting::Item, &mut openings);
    assert!(openings.is_empty(), "an opening was started");
    assert!(!here.is_registered(id), "the session was registered");
}

/// Two put-offs over one read of the same items, as two processes that found a session neither
/// can open make, count one attempt between them and tell one change.
#[tokio::test(start_paused = true)]
async fn two_put_offs_over_one_read_count_one_attempt_and_tell_one_change() {
    let store =
        Store::with_clock_for_test(Clock::following_tokio_for_test(start_of_the_tests())).await;
    let id = meka_store::testing::plain_session(&store, "hello").await;
    let item = left(&store, id, "a message").await;
    let read = store
        .inbox_store()
        .take_pending(id, &[], store.clock().now())
        .await
        .expect("read");
    let ceiling = Duration::from_secs(3600);

    let first = put_off_for_the_longest_wait(&store, &read, ceiling, None).await;
    let second = put_off_for_the_longest_wait(&store, &read, ceiling, None).await;
    assert_eq!(first.len(), 1, "{first:?}");
    assert!(second.is_empty(), "{second:?}");
    assert_eq!(item_now(&store, item.id).await.attempts, 1);
}

// The cap, and what keeps a session loaded.

/// With one turn slot held by another session, the work of a second waits at the cap, and opens
/// once when the slot is given back: woken by the slot, not by the next poll.
#[tokio::test(start_paused = true)]
async fn with_one_slot_the_work_of_a_second_session_waits_and_opens_once_the_slot_is_free() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install
        .open_with(&scripts, Serves::Held, RuntimeSettings {
            max_concurrent_turns: Some(1),
            ..settings()
        })
        .await;
    let store = runtime.store_for_test();
    let first = stored(&install, &runtime).await;
    let second = stored(&install, &runtime).await;
    let gate = CancellationToken::new();
    let holder = scripts.give(first, vec![holding(&gate)]);
    let waiter = scripts.give(second, vec![text_round("read"), text_round("again")]);
    let running = resident(&runtime, first).await;
    let mut events = within(running.attach(Observer::default()))
        .await
        .expect("attached");
    within(running.start(says("hold"))).await.expect("admitted");
    within(holder.streams_reach(1)).await;
    resident(&runtime, second).await;
    left(&store, second, "waiting work").await;

    wait(POLL.as_secs() + 1).await;
    assert!(waiter.streams().is_empty(), "the work waits at the cap");

    gate.cancel();
    next_end(&mut events).await;
    let freed = Instant::now();
    within(waiter.streams_reach(1)).await;
    assert!(
        freed.elapsed() < Duration::from_secs(1),
        "opened by a poll: {:?}",
        freed.elapsed()
    );
    wait(3 * POLL.as_secs()).await;
    assert_eq!(waiter.streams().len(), 1, "opened more than once");
}

/// The watcher's wakes and the fires it tells are not activity: a session at the cap that the
/// watcher wakes at every poll for its item, and tells of a fire at every sweep, is let go for
/// idleness all the same.
#[tokio::test(start_paused = true)]
async fn what_the_watcher_sends_a_session_keeps_it_loaded_no_longer() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install
        .open_with(&scripts, Serves::Held, RuntimeSettings {
            idle_release: Some(Duration::from_secs(60)),
            max_concurrent_turns: Some(1),
            ..settings()
        })
        .await;
    let store = runtime.store_for_test();
    let first = stored(&install, &runtime).await;
    let second = stored(&install, &runtime).await;
    let gate = CancellationToken::new();
    let holder = scripts.give(first, vec![holding(&gate)]);
    let running = resident(&runtime, first).await;
    within(running.start(says("hold"))).await.expect("admitted");
    within(holder.streams_reach(1)).await;
    resident(&runtime, second).await;
    left(&store, second, "waiting work").await;
    let now = store.clock().now();
    store
        .schedule_store()
        .create_schedule(
            &Schedule {
                attempts: 0,
                id: Uuid::new_v4().to_string(),
                session_id: second,
                timing: Timing::Every(POLL),
                prompt: "check the build".to_string(),
                gate: None,
                created_at: now,
                last_fired_at: None,
                next_fire_at: now,
            },
            usize::MAX,
        )
        .await
        .expect("the schedule");

    wait(30).await;
    assert!(runtime.lookup(second).is_some(), "let go early");
    wait(40).await;
    assert!(!runtime.is_registered(second), "kept loaded by the watcher");
    gate.cancel();
}

// The sweep.

/// A gate is judged at the level its session runs at, as its task shows it, not the level its row
/// was written to behind its back: a session at `none` whose row says `read` has no gate run, and
/// one at `read` whose row says `none` has its gate run and its fire queued.
#[tokio::test(start_paused = true)]
async fn a_gate_is_judged_at_the_session_s_live_level_not_its_row_s() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.open(&scripts, Serves::Held).await;
    let store = runtime.store_for_test();
    std::fs::write(install.work().join("probe.txt"), "the build is green").expect("a file");
    let lowered = stored(&install, &runtime).await;
    let kept = stored(&install, &runtime).await;
    let provider = scripts.give(kept, vec![text_round("checked")]);
    let at_none = resident(&runtime, lowered).await;
    within(at_none.set(SettingChange::Level(Permission::None)))
        .await
        .expect("lowered");
    resident(&runtime, kept).await;
    for (id, level) in [(lowered, Permission::Read), (kept, Permission::None)] {
        store
            .update_session(id, SessionPatch {
                permission: Some(level),
                ..SessionPatch::default()
            })
            .await
            .expect("written behind its back");
    }
    let withheld = due_schedule(&store, lowered, Some(reading("probe.txt"))).await;
    let fired = due_schedule(&store, kept, Some(reading("probe.txt"))).await;

    wait(POLL.as_secs() + 1).await;
    let held_back = schedule_now(&store, lowered, &withheld.id).await;
    assert!(held_back.last_fired_at.is_none(), "{held_back:?}");
    assert_eq!(held_back.attempts, 0, "its gate was claimed: {held_back:?}");
    assert!(
        held_back
            .gate
            .as_ref()
            .is_some_and(|gate| gate.last_output.is_none()),
        "its gate ran: {held_back:?}"
    );
    let ran = schedule_now(&store, kept, &fired.id).await;
    assert!(ran.last_fired_at.is_some(), "{ran:?}");
    within(provider.streams_reach(1)).await;
}

/// The sweep reads a session's live level without its mailbox: a pass completes, and queues the
/// fire, while the session reads nothing; the fire is told once it reads again.
#[tokio::test(start_paused = true)]
async fn a_sweep_completes_its_pass_while_a_session_s_mailbox_is_not_read() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.open(&scripts, Serves::Held).await;
    let store = runtime.store_for_test();
    let id = stored(&install, &runtime).await;
    let provider = scripts.give(id, vec![text_round("checked")]);
    let handle = resident(&runtime, id).await;
    let schedule = due_schedule(&store, id, None).await;
    let go_on = handle.stall_for_test();

    wait(POLL.as_secs() + 1).await;
    let swept = schedule_now(&store, id, &schedule.id).await;
    assert!(swept.last_fired_at.is_some(), "the pass waited: {swept:?}");
    assert!(provider.streams().is_empty());

    drop(go_on);
    within(provider.streams_reach(1)).await;
}

/// With `[schedule].enabled` off no sweep runs, and the inbox is watched all the same.
#[tokio::test(start_paused = true)]
async fn with_schedules_off_nothing_is_swept_and_the_inbox_is_watched_all_the_same() {
    let install = Install::with("\n[schedule]\nenabled = false\n");
    let scripts = Scripts::new();
    let runtime = install.open(&scripts, Serves::Held).await;
    let store = runtime.store_for_test();
    let id = stored(&install, &runtime).await;
    let provider = scripts.give(id, vec![text_round("read")]);
    resident(&runtime, id).await;
    let schedule = due_schedule(&store, id, None).await;
    left(&store, id, "a message").await;

    wait(POLL.as_secs() + 1).await;
    assert!(unswept(&store, &schedule).await, "the schedule was swept");
    tokio::time::timeout(Duration::from_secs(60), provider.streams_reach(1))
        .await
        .expect("the item opened a turn");
}

/// A process that serves the sessions it holds sweeps no schedule of a dormant session.
#[tokio::test(start_paused = true)]
async fn under_held_the_schedule_of_a_dormant_session_is_not_swept() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.open(&scripts, Serves::Held).await;
    let store = runtime.store_for_test();
    let id = stored(&install, &runtime).await;
    let schedule = due_schedule(&store, id, None).await;

    wait(POLL.as_secs() + 1).await;
    assert!(unswept(&store, &schedule).await, "the schedule was swept");
}

/// A process that serves the sessions nobody holds sweeps no schedule of a session another
/// runtime holds: that process's to take.
#[tokio::test(start_paused = true)]
async fn under_unheld_the_schedule_of_a_session_held_elsewhere_is_not_swept() {
    let install = Install::new();
    let scripts = Scripts::new();
    let here = install.open(&scripts, Serves::Unheld).await;
    let other = install.open(&scripts, Serves::Nothing).await;
    let store = here.store_for_test();
    let id = stored(&install, &here).await;
    resident(&other, id).await;
    let schedule = due_schedule(&store, id, None).await;

    wait(POLL.as_secs() + 1).await;
    assert!(unswept(&store, &schedule).await, "the schedule was swept");
}

/// After `begin_leaving` the watcher wakes and opens nothing, and the sweep takes no schedule:
/// nothing would read the fire.
#[tokio::test(start_paused = true)]
async fn after_begin_leaving_nothing_is_woken_opened_or_swept() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.open(&scripts, Serves::Unheld).await;
    let store = runtime.store_for_test();
    let id = stored(&install, &runtime).await;
    let item = left(&store, id, "a message").await;
    let schedule = due_schedule(&store, id, None).await;

    runtime.begin_leaving();
    runtime.tell(id, Waiting::Item);
    wait(POLL.as_secs() + 1).await;
    assert!(!runtime.is_registered(id), "opened while leaving");
    assert_eq!(scripts.asked_for(id), 0);
    assert!(untouched(&item_now(&store, item.id).await));
    assert!(unswept(&store, &schedule).await, "swept while leaving");
}

/// A lease the sweep holds on a gate it is running when the runtime shuts down is handed back:
/// the schedule is due again for a second runtime on the same store file, which fires it, with no
/// attempt counted for the gate cut short.
#[cfg(unix)]
#[tokio::test(start_paused = true)]
async fn a_lease_held_at_shutdown_is_handed_back_and_another_runtime_fires_the_schedule() {
    let install = Install::new();
    let scripts = Scripts::new();
    let first = install.open(&scripts, Serves::Unheld).await;
    let store = first.store_for_test();
    let id = stored(&install, &first).await;
    let provider = scripts.give(id, vec![text_round("checked")]);
    let fifo = install.work().join("probe.txt");
    let path = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).expect("a path");
    // SAFETY: a nul-terminated path this test owns; `mkfifo` writes nothing back.
    assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0, "mkfifo");
    let schedule = due_schedule(&store, id, Some(reading("probe.txt"))).await;

    // A writer's open of the fifo returns when a reader opens it: the gate, once it is past its
    // lease. The open holds the paused clock while it waits, as a store call does, so the poll
    // is reached by moving the clock.
    let opening = tokio::task::spawn_blocking({
        let fifo = fifo.clone();
        move || std::fs::OpenOptions::new().write(true).open(fifo)
    });
    tokio::time::advance(POLL + Duration::from_secs(1)).await;
    let writer = within(opening)
        .await
        .expect("the open returns")
        .expect("the gate reads the fifo");
    let leased = schedule_now(&store, id, &schedule.id).await;
    assert_eq!(leased.attempts, 1, "{leased:?}");

    within(first.shutdown()).await;
    drop(writer);
    std::fs::remove_file(&fifo).expect("the fifo goes");
    std::fs::write(&fifo, "the build is green").expect("a file");
    let second = install.open(&scripts, Serves::Unheld).await;
    let handed_back = schedule_now(&second.store_for_test(), id, &schedule.id).await;
    assert_eq!(handed_back.attempts, 0, "{handed_back:?}");
    assert!(handed_back.last_fired_at.is_none(), "{handed_back:?}");

    wait(POLL.as_secs() + 1).await;
    tokio::time::timeout(Duration::from_secs(60), provider.streams_reach(1))
        .await
        .expect("the second runtime fires the schedule");
    let fired = schedule_now(&second.store_for_test(), id, &schedule.id).await;
    assert!(fired.last_fired_at.is_some(), "{fired:?}");
}

/// The items an opening's refusal puts off are told on the process stream, each with the refusal
/// and whose session it is: the session they wait for is resident nowhere to tell them. A
/// sub-agent's is refused as not drivable, which puts nothing off, but for a refusal the opening
/// met before it could ask.
#[tokio::test(start_paused = true)]
async fn the_items_an_opening_s_refusal_puts_off_are_told_with_the_refusal() {
    let store =
        Store::with_clock_for_test(Clock::following_tokio_for_test(start_of_the_tests())).await;
    let id = meka_store::testing::plain_session(&store, "hello").await;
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
        .expect("a sub-agent's session");
    drop(lock);
    let stream = Arc::new(ProcessStream::new(store.clock(), 256));
    let mut process = stream.subscribe(ReadFrom::Now);

    for (session, whose_it_is) in [(id, Sharing::Root), (child, Sharing::Child)] {
        let item = left(&store, session, "a message").await;
        Watching {
            stream: Arc::clone(&stream),
            ..watching(&store, Serves::Unheld)
        }
        .opened(
            session,
            None,
            Err(MekaError::Usage("no working directory".to_string())),
        )
        .await;
        let told = futures::FutureExt::now_or_never(process.next())
            .flatten()
            .expect("the put-off is told");
        match &*told.event {
            ProcessEvent::Inbox {
                session: told_of,
                whose,
                change,
            } => {
                assert_eq!(
                    (*told_of, *whose, change.item.id),
                    (session, whose_it_is, item.id)
                );
                assert!(
                    matches!(change.failure.as_deref(), Some(MekaError::Usage(_))),
                    "{change:?}"
                );
            }
            other => panic!("an inbox change is told: {other:?}"),
        }
    }
}

/// The items an opening's refusal puts off keep the refusal as the process states an error on an
/// item.
#[tokio::test(start_paused = true)]
async fn the_items_an_opening_s_refusal_puts_off_keep_it_as_the_process_states_it() {
    let store =
        Store::with_clock_for_test(Clock::following_tokio_for_test(start_of_the_tests())).await;
    let id = meka_store::testing::plain_session(&store, "hello").await;
    let item = left(&store, id, "a message").await;

    Watching {
        item_error_text: Some(Arc::new(|error: &MekaError| format!("stated: {error}"))),
        ..watching(&store, Serves::Unheld)
    }
    .opened(
        id,
        None,
        Err(MekaError::Usage("no working directory".to_string())),
    )
    .await;
    let put_off = item_now(&store, item.id).await;
    assert_eq!(
        (put_off.attempts, put_off.last_error.as_deref()),
        (1, Some("stated: no working directory"))
    );
}
