//! The process on the real engine: runtimes opened over a store file in a temporary directory, two
//! of them over one file standing in for two processes, a scripted provider for each session, the
//! store's clock following tokio's paused one. Every test paces itself on an event or an answer; a
//! wait a deadlock would make endless is bounded by [`within`].

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use chrono::{DateTime, Utc};
use meka_base::{
    clock::Clock,
    config::{CliOverrides, Environment},
    conversation::{PromptRetention, Role},
    error::{ErrorKind, RecordedFailure},
    inbox::InboxState,
    paths::Directories,
    task::TaskStatus,
    turn::TurnStatus,
};
use meka_provider::mock::{MockEvent, MockProvider, MockStopReason, text_round};
use tokio_util::sync::CancellationToken;

use super::*;
use crate::{
    event::{Event, TurnEvent},
    handle::{NewTurn, SettingChange, TurnInput, TurnOrigin, Undelivered},
};

fn start_of_the_tests() -> DateTime<Utc> {
    "2030-01-01T00:00:00Z".parse().expect("a time")
}

/// `future`, which must end: under a paused clock the bound is reached only when nothing else can
/// run, which is a deadlock.
pub(crate) async fn within<T>(future: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(3600), future)
        .await
        .expect("the runtime does not wait forever")
}

/// An installation in a temporary directory: one configured profile, a store file, and a working
/// directory for the sessions it opens.
pub(crate) struct Install {
    root: tempfile::TempDir,
    directories: Directories,
}

/// The installation's `config.toml`: two profiles on one account, and two levels enabled.
pub(crate) const CONFIG: &str = "default_profile = \"test-profile\"\n\n[accounts.test]\nbackend = \
                      \"openai-chat-completions\"\nbase_url = \"http://127.0.0.1:9/\"\n\n\
                      [profiles.test-profile]\naccount = \"test\"\nmodel = \"test-model\"\n\n\
                      [profiles.other-profile]\naccount = \"test\"\nmodel = \"other-model\"\n\n\
                      [permissions]\ndefault = \"read\"\nenabled = [\"read\", \"workspace\"]\n";

impl Install {
    pub(crate) fn new() -> Self {
        Self::with("")
    }

    /// An installation whose `config.toml` adds `more` to [`CONFIG`].
    pub(crate) fn with(more: &str) -> Self {
        Self::configured(&format!("{CONFIG}{more}"))
    }

    /// An installation whose `config.toml` is `config`.
    pub(crate) fn configured(config_toml: &str) -> Self {
        let root = tempfile::tempdir().expect("a temporary directory");
        let config = root.path().join("config");
        let data = root.path().join("data");
        std::fs::create_dir_all(&config).expect("the config directory");
        std::fs::create_dir_all(&data).expect("the data directory");
        std::fs::create_dir_all(root.path().join("work")).expect("the working directory");
        std::fs::write(config.join("config.toml"), config_toml).expect("config.toml");
        Self {
            directories: Directories::new(Some(config), Some(data)),
            root,
        }
    }

    /// A runtime over this installation's store, whose sessions run on `scripts`.
    pub(crate) async fn runtime(&self, scripts: &Arc<Scripts>) -> Runtime {
        self.open(scripts, Serves::Held).await.runtime
    }

    /// A runtime that serves `serves`, as it opens.
    pub(crate) async fn open(&self, scripts: &Arc<Scripts>, serves: Serves) -> Opened {
        self.open_with(scripts, serves, settings()).await
    }

    /// A runtime that runs its sessions as `settings` says.
    pub(crate) async fn runtime_with(
        &self,
        scripts: &Arc<Scripts>,
        settings: RuntimeSettings,
    ) -> Runtime {
        self.open_with(scripts, Serves::Held, settings)
            .await
            .runtime
    }

    async fn open_with(
        &self,
        scripts: &Arc<Scripts>,
        serves: Serves,
        settings: RuntimeSettings,
    ) -> Opened {
        self.open_with_tools(scripts, serves, settings, Vec::new())
            .await
    }

    /// [`Self::open_with`], each session's registry given `tools` beside its own.
    pub(crate) async fn open_with_tools(
        &self,
        scripts: &Arc<Scripts>,
        serves: Serves,
        settings: RuntimeSettings,
        tools: Vec<Arc<dyn meka_tools::Tool>>,
    ) -> Opened {
        self.open_as(
            scripts,
            (serves, settings, tools),
            CliOverrides::default(),
            (None, None, None),
        )
        .await
    }

    /// A runtime that serves `serves` and runs its sessions as `settings` says, stating an error on
    /// an inbox item it puts off or gives up on with `text`.
    pub(crate) async fn open_stating(
        &self,
        scripts: &Arc<Scripts>,
        serves: Serves,
        settings: RuntimeSettings,
        text: ItemErrorText,
    ) -> Opened {
        self.open_as(
            scripts,
            (serves, settings, Vec::new()),
            CliOverrides::default(),
            (None, Some(text), None),
        )
        .await
    }

    /// A runtime that words an error with `text` in the reason an item it gives up on keeps.
    pub(crate) async fn runtime_wording(
        &self,
        scripts: &Arc<Scripts>,
        text: ItemErrorText,
    ) -> Runtime {
        self.open_as(
            scripts,
            (Serves::Held, settings(), Vec::new()),
            CliOverrides::default(),
            (None, None, Some(text)),
        )
        .await
        .runtime
    }

    /// A runtime that serves nothing on its own, started on the command line `overrides`, with
    /// `serving`, a host's own part of serving the file.
    pub(crate) async fn runtime_started(
        &self,
        scripts: &Arc<Scripts>,
        overrides: CliOverrides,
        serving: Option<Box<dyn HostServing>>,
    ) -> Runtime {
        self.open_as(
            scripts,
            (Serves::Nothing, settings(), Vec::new()),
            overrides,
            (serving, None, None),
        )
        .await
        .runtime
    }

    /// A runtime that serves nothing on its own, with `serving`, a host's own part of serving the
    /// file, that words an error with `text` inside a sentence of the runtime's own.
    pub(crate) async fn runtime_started_wording(
        &self,
        scripts: &Arc<Scripts>,
        serving: Box<dyn HostServing>,
        text: ItemErrorText,
    ) -> Runtime {
        self.open_as(
            scripts,
            (Serves::Nothing, settings(), Vec::new()),
            CliOverrides::default(),
            (Some(serving), None, Some(text)),
        )
        .await
        .runtime
    }

    async fn open_as(
        &self,
        scripts: &Arc<Scripts>,
        (serves, settings, tools): (Serves, RuntimeSettings, Vec<Arc<dyn meka_tools::Tool>>),
        overrides: CliOverrides,
        (serving, item_error_text, item_reason_text): (
            Option<Box<dyn HostServing>>,
            Option<ItemErrorText>,
            Option<ItemErrorText>,
        ),
    ) -> Opened {
        let config = ResolvedConfig::resolve(overrides, &Environment::default(), &self.directories);
        Runtime::open(RuntimeSetup {
            one_shot: false,
            mcp_without_servers: true,
            serving,
            item_error_text,
            item_reason_text,
            config,
            clock: Clock::following_tokio_for_test(start_of_the_tests()),
            serves,
            settings,
            providers: Some(scripts.factory()),
            tools,
        })
        .await
        .expect("the runtime opens")
    }

    /// A runtime whose sessions run on the providers its profiles configure, not on a script.
    pub(crate) async fn runtime_on_its_profiles(&self) -> Runtime {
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
            clock: Clock::following_tokio_for_test(start_of_the_tests()),
            serves: Serves::Held,
            settings: settings(),
            providers: None,
            tools: Vec::new(),
        })
        .await
        .expect("the runtime opens")
        .runtime
    }

    /// The store file, opened again as a process that starts after this one would.
    pub(crate) async fn store_again(&self) -> Store {
        let path = store_path(&self.directories).expect("the store's path");
        Store::open(
            &path,
            &meka_store::migrations::Context::default(),
            Clock::following_tokio_for_test(start_of_the_tests()),
        )
        .await
        .expect("the store opens again")
    }

    /// A process made for a command over `store`, as `main` makes one, on this installation's
    /// settings as `overrides` resolve them.
    pub(crate) fn commands_runtime(&self, store: &Store, overrides: CliOverrides) -> Runtime {
        let config = ResolvedConfig::resolve(overrides, &Environment::default(), &self.directories);
        Runtime::for_commands(config, store.clone())
    }

    /// The installation's `config.toml`.
    pub(crate) fn config_file(&self) -> PathBuf {
        self.directories.config_file().expect("a config file")
    }

    pub(crate) fn work(&self) -> PathBuf {
        self.root.path().join("work")
    }

    /// Serve `config` as the installation's file now, in `runtime`'s catalog.
    pub(crate) fn serve(&self, runtime: &Runtime, config: &str) {
        std::fs::write(
            self.directories.config_file().expect("a config file"),
            config,
        )
        .expect("config.toml");
        let file = meka_base::config::load_config_file_or_err(&self.directories).expect("parses");
        runtime.process.assembly.providers.replace_catalog(&file);
    }

    pub(crate) fn session(&self) -> NewSession {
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

/// How the tests' runtimes run their sessions: never let go for idleness, no cap.
pub(crate) fn settings() -> RuntimeSettings {
    RuntimeSettings {
        idle_release: None,
        delete_when_idle: false,
        max_concurrent_turns: None,
        inbox_retry_ceiling: Duration::from_secs(60),
        reattach_grace: Duration::from_secs(30),
        shutdown_grace: Duration::from_secs(5),
        replay_events: 256,
        default_directory: None,
    }
}

/// One scripted provider a session, by the session's id: the one the factory hands a session it
/// opens, and which sessions it was asked for. A session it was given none for takes the next of
/// the children's, in the order they were given: a sub-agent's id is new as it is spawned.
#[derive(Default)]
pub(crate) struct Scripts {
    by_session: Mutex<HashMap<Option<Uuid>, Arc<MockProvider>>>,
    asked: Mutex<Vec<Option<Uuid>>>,
    /// Told each time the factory is asked: a creating opening asks ahead of its row's write.
    asking: tokio::sync::Notify,
    children: Mutex<std::collections::VecDeque<Arc<MockProvider>>>,
}

impl Scripts {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// The script session `id` runs on once it is next opened.
    pub(crate) fn give(&self, id: Uuid, rounds: Vec<Vec<MockEvent>>) -> Arc<MockProvider> {
        self.give_delivering(id, meka_provider::DeferredToolDelivery::Appended, rounds)
    }

    /// [`Self::give`] on a wire with `delivery`.
    pub(crate) fn give_delivering(
        &self,
        id: Uuid,
        delivery: meka_provider::DeferredToolDelivery,
        rounds: Vec<Vec<MockEvent>>,
    ) -> Arc<MockProvider> {
        let provider = Arc::new(MockProvider::from_rounds(rounds).delivering(delivery));
        meka_base::sync::lock(&self.by_session).insert(Some(id), Arc::clone(&provider));
        provider
    }

    /// The script the next session opened that was given none runs on: a sub-agent's.
    pub(crate) fn give_child(&self, rounds: Vec<Vec<MockEvent>>) -> Arc<MockProvider> {
        let provider = Arc::new(MockProvider::from_rounds(rounds));
        meka_base::sync::lock(&self.children).push_back(Arc::clone(&provider));
        provider
    }

    /// [`Self::give_child`] on a wire with `delivery`.
    pub(crate) fn give_child_delivering(
        &self,
        delivery: meka_provider::DeferredToolDelivery,
        rounds: Vec<Vec<MockEvent>>,
    ) -> Arc<MockProvider> {
        let provider = Arc::new(MockProvider::from_rounds(rounds).delivering(delivery));
        meka_base::sync::lock(&self.children).push_back(Arc::clone(&provider));
        provider
    }

    /// The script a session with no row yet runs on.
    pub(crate) fn give_unwritten(&self, rounds: Vec<Vec<MockEvent>>) -> Arc<MockProvider> {
        let provider = Arc::new(MockProvider::from_rounds(rounds));
        meka_base::sync::lock(&self.by_session).insert(None, Arc::clone(&provider));
        provider
    }

    /// How many times the factory was asked for session `id`'s provider.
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
            scripts.asking.notify_waiters();
            let child = || meka_base::sync::lock(&scripts.children).pop_front();
            let provider: Arc<dyn meka_provider::Provider> =
                meka_base::sync::lock(&scripts.by_session)
                    .entry(session)
                    .or_insert_with(|| {
                        child().unwrap_or_else(|| Arc::new(MockProvider::from_rounds(Vec::new())))
                    })
                    .clone();
            provider
        })
    }
}

pub(crate) fn says(words: &str) -> NewTurn {
    NewTurn {
        input: TurnInput::words(words.to_string(), Vec::new()).expect("words"),
        origin: TurnOrigin::Person,
        if_unanswered: PromptRetention::Keep,
        held: false,
    }
}

/// A session created in `runtime`, its row written, and let go again: stored and dormant.
pub(crate) async fn stored(install: &Install, runtime: &Runtime) -> Uuid {
    let handle = within(runtime.create(install.session()))
        .await
        .expect("the session is created");
    let id = handle.id().expect("its row is written");
    within(handle.release(Undelivered::Stay))
        .await
        .expect("released");
    id
}

/// Run one turn on `handle` and wait for its end.
pub(crate) async fn run_a_turn(handle: &SessionHandle, words: &str) {
    let mut subscription = within(handle.attach(Observer::default()))
        .await
        .expect("attached");
    within(handle.start(says(words))).await.expect("admitted");
    loop {
        let published = within(subscription.next())
            .await
            .expect("the subscription goes on");
        if matches!(&*published.event, Event::Turn(TurnEvent::Ended(_))) {
            return;
        }
    }
}

/// Wait until nothing in this process holds session `id`'s lock: what the tasks of a runtime that
/// was dropped held goes as the scheduler gets to them.
pub(crate) async fn lock_is_free(store: &Store, id: Uuid) -> bool {
    for _ in 0..1000 {
        if store.lock_session(id).is_ok() {
            return true;
        }
        tokio::task::yield_now().await;
    }
    false
}

/// What a `create` that must be refused was refused with.
fn refusal_of(created: Result<SessionHandle>) -> MekaError {
    match created {
        Ok(_) => panic!("created what must be refused"),
        Err(refused) => refused,
    }
}

/// A turn row on session `id` with no ending, as a holder that died leaves one.
async fn left_open(store: &Store, id: Uuid) -> Uuid {
    let turn = Uuid::new_v4();
    store
        .turn_store()
        .open_turn(
            id,
            turn,
            meka_base::turn::TurnSource::Client,
            Permission::Read,
            &start_of_the_tests().to_rfc3339(),
        )
        .await
        .expect("a turn row");
    turn
}

/// Whether turn `turn` of session `id` still has no ending.
async fn still_open(store: &Store, id: Uuid, turn: Uuid) -> bool {
    store
        .turn_store()
        .get_turn(id, turn)
        .await
        .expect("the turns read")
        .expect("the turn's row")
        .ended_at
        .is_none()
}

/// The row of session `id` as the store has it.
pub(crate) async fn row(store: &Store, id: Uuid) -> SessionSummary {
    store
        .session_info(id)
        .await
        .expect("the row reads")
        .expect("the row")
}

/// What session `id` opens with, as its opening hands its task the parts.
async fn opened(runtime: &Runtime, id: Uuid, options: OpenOptions) -> Result<SessionParts> {
    let (hand, handed) = oneshot::channel();
    let key = runtime.process.registry.lock().key();
    assert!(
        hand.send(Residence {
            registry: Arc::clone(&runtime.process.registry),
            key,
        })
        .is_ok()
    );
    runtime
        .process
        .opening()
        .stored(id, options, None, None, handed)
        .await
}

/// What the session `new` asks for is created with, as its opening hands its task the parts, behind
/// a handle whose task never takes them.
async fn created(runtime: &Runtime, new: NewSession) -> Result<SessionParts> {
    let (handle, task) = session::open(None, std::future::pending());
    let key = runtime.process.registry.lock().key();
    let parts = runtime
        .process
        .opening()
        .create(new, &handle, Residence {
            registry: Arc::clone(&runtime.process.registry),
            key,
        })
        .await;
    task.abort();
    parts
}

/// A reply that takes its time to stop: a stop waits it out.
pub(crate) fn stalled() -> Vec<MockEvent> {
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

/// A session open in one process is held there: another asks the registry, finds nothing, takes
/// the lock and is refused; once the first lets it go, the other opens it.
#[tokio::test(start_paused = true)]
async fn a_session_open_in_one_runtime_is_locked_in_another_until_the_first_lets_it_go() {
    let install = Install::new();
    let scripts = Scripts::new();
    let first = install.runtime(&scripts).await;
    let second = install.runtime(&scripts).await;
    let handle = within(first.create(install.session()))
        .await
        .expect("created");
    let id = handle.id().expect("its row is written");

    let refused = within(second.session(id).status()).await;
    assert!(
        matches!(&refused, Err(MekaError::SessionLocked(locked)) if *locked == id),
        "{refused:?}"
    );
    assert_eq!(
        second.registered_for_test(),
        0,
        "an opening that failed leaves nothing registered"
    );

    within(handle.release(Undelivered::Stay))
        .await
        .expect("released");
    let status = within(second.session(id).status())
        .await
        .expect("the other runtime opens it once it is let go");
    assert_eq!(status.record.id(), Some(id));
}

/// An opening of a dormant session whose lock is held for an instant, as the sweep and the watcher
/// hold it to ask whether another process does, opens once it is let go: what held it held it for
/// nobody.
#[tokio::test(start_paused = true)]
async fn an_opening_refused_for_an_instant_by_a_probe_of_the_lock_opens_all_the_same() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let id = stored(&install, &runtime).await;
    assert!(lock_is_free(&store, id).await, "dormant");
    let probe = store.lock_session(id).expect("the probe takes the lock");

    let opening = runtime.session(id).status();
    tokio::time::sleep(PROBE_GRACE / 2).await;
    drop(probe);

    let status = within(opening).await.expect("opens");
    assert_eq!(status.record.id(), Some(id));
}

/// An edit of a dormant session's rows under its lock, here an export, whose lock is held for an
/// instant as a probe holds it, is made once it is let go.
#[tokio::test(start_paused = true)]
async fn a_dormant_edit_refused_for_an_instant_by_a_probe_of_the_lock_is_made_all_the_same() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let id = stored(&install, &runtime).await;
    assert!(lock_is_free(&store, id).await, "dormant");
    let probe = store.lock_session(id).expect("the probe takes the lock");

    let exported = runtime.catalog().export(id);
    tokio::time::sleep(PROBE_GRACE / 2).await;
    drop(probe);

    within(exported).await.expect("exported");
}

/// A delete of a dormant session whose lock is held for an instant as a probe holds it deletes it
/// once it is let go.
#[tokio::test(start_paused = true)]
async fn a_dormant_delete_refused_for_an_instant_by_a_probe_of_the_lock_deletes_all_the_same() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let id = stored(&install, &runtime).await;
    assert!(lock_is_free(&store, id).await, "dormant");
    let probe = store.lock_session(id).expect("the probe takes the lock");

    let deleted = runtime.catalog().delete(id);
    tokio::time::sleep(PROBE_GRACE / 2).await;
    drop(probe);

    within(deleted).await.expect("deleted");
    assert!(!store.session_exists(id).await.expect("reads"), "deleted");
}

/// Two calls for one session before it has opened share the opening: one session, one engine,
/// one handle's mailbox.
#[tokio::test(start_paused = true)]
async fn two_calls_for_one_session_at_once_share_one_opening() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let id = stored(&install, &runtime).await;

    let first = runtime.session(id);
    let second = runtime.session(id);
    assert!(first.is_same_session_as(&second));
    within(first.status()).await.expect("the first serves");
    within(second.status()).await.expect("the second serves");
    assert_eq!(scripts.asked_for(id), 1, "one engine was built for both");
}

/// A runtime dropped without shutting down leaves what a process that died leaves: a turn row
/// with no ending, a task row still running. The next holder retires both under the lock, the
/// turn as failed on a sentence of its own, and touches nothing else of the turn: its prompt is
/// still in the conversation. Every session the runtime held goes with it: one leaving and the
/// successor waiting for it, and one created at its first turn, mid-turn.
#[tokio::test(start_paused = true)]
async fn what_a_runtime_dropped_without_shutting_down_left_open_is_retired_by_the_next_holder() {
    let install = Install::new();
    let scripts = Scripts::new();
    let first = install.runtime(&scripts).await;
    let second = install.runtime(&scripts).await;
    let store = second.store_for_test();
    let id = stored(&install, &first).await;
    let gate = CancellationToken::new();
    let provider = scripts.give(id, vec![vec![MockEvent::Hold { gate: gate.clone() }]]);

    // A reply that outlasts any bound of the test keeps this one leaving until it is dropped.
    let superseded = stored(&install, &first).await;
    let stalling = scripts.give(superseded, vec![vec![MockEvent::Stall { ms: 86_400_000 }]]);
    let leaving = first.session(superseded);
    within(leaving.start(says("stalled")))
        .await
        .expect("admitted");
    within(stalling.streams_reach(1)).await;
    let release = leaving.release(Undelivered::Stay);
    within(leaving.status())
        .await
        .expect("a session that is leaving answers");
    let successor = first.session(superseded);
    assert!(!successor.is_same_session_as(&leaving));

    let handle = first.session(id);
    let turn = within(handle.start(says("left running")))
        .await
        .expect("admitted")
        .turn_id;
    within(provider.streams_reach(1)).await;

    // Last, so nothing asks the registry for a session after this one's row is written.
    let held = CancellationToken::new();
    let unwritten = scripts.give_unwritten(vec![vec![MockEvent::Hold { gate: held.clone() }]]);
    let created = within(first.create(NewSession {
        write_row: WriteRow::AtFirstTurn,
        ..install.session()
    }))
    .await
    .expect("created");
    within(created.start(says("first words")))
        .await
        .expect("admitted");
    within(unwritten.streams_reach(1)).await;
    let written = within(async {
        loop {
            if let Some(id) = created.id() {
                return id;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await;

    let task = meka_store::background::testing::task_fixture(&store, id, "left running").await;
    drop((handle, leaving, release, successor, created));
    drop(first);
    assert!(
        lock_is_free(&store, id).await,
        "the dropped runtime's session and turn are gone, and their lock with them"
    );
    assert!(
        lock_is_free(&store, superseded).await,
        "the session leaving and its successor are gone"
    );
    assert!(
        lock_is_free(&store, written).await,
        "the session written at its first turn is gone"
    );

    within(second.session(id).status())
        .await
        .expect("the next holder opens it");
    let record = store
        .turn_store()
        .get_turn(id, turn)
        .await
        .expect("the turns read")
        .expect("the turn's row");
    assert!(
        record.ended_at.is_some(),
        "the turn reads back with an ending"
    );
    assert_eq!(record.status, Some(TurnStatus::Failed));
    let error = record.error.expect("what it failed on");
    assert_eq!(error.kind, ErrorKind::Internal);
    assert_eq!(error.failure, RecordedFailure::of(&holder_gone()));
    let task = store
        .background_store()
        .background_task_by_id(&task.id)
        .await
        .expect("the tasks read")
        .expect("the task's row");
    assert_eq!(task.status, TaskStatus::Interrupted);
    let conversation = store
        .load_conversation(id)
        .await
        .expect("the conversation")
        .conversation;
    assert!(
        conversation.iter().any(|message| {
            message.role == Role::User
                && message.content.iter().any(|block| {
                    matches!(block,
                meka_base::conversation::ContentBlock::Text { text, .. } if text == "left running")
                })
        }),
        "the prompt stays"
    );
    gate.cancel();
    held.cancel();
}

/// A session left without a release, its runtime dropped without shutting down, lets go of its
/// lock in this process though the MCP client it followed outlives it: the next open takes it
/// rather than being refused as locked until the process restarts. A process that serves always
/// holds an MCP client, which the session's registry follows: with no server configured, and with
/// one whose tools the registry carries. The server cannot change the answer: its tools point from
/// the session to the client, and the client reaches a session only through the registry it
/// follows, which a session has with no server too; the case with one shows its tools hold nothing.
#[tokio::test(start_paused = true)]
async fn a_session_dropped_unreleased_lets_go_of_its_lock() {
    // The server is disabled, so no process is started for it: its tools are listed by hand.
    let a_server = "\n[[mcp.servers]]\nname = \"srv\"\ntransport = \"stdio\"\n\
                    command = \"true\"\ndisabled = true\n";
    let mut freed = Vec::new();
    for (servers, named) in [("", "no server"), (a_server, "a server")] {
        let install = Install::with(servers);
        let scripts = Scripts::new();
        let first = install.runtime(&scripts).await;
        let manager = first
            .process
            .assembly
            .mcp_manager
            .clone()
            .expect("a client, always");
        if !servers.is_empty() {
            crate::session::tests::publish(&manager, "srv", &["mcp__srv__a"], &[]).await;
        }
        let handle = within(first.create(install.session()))
            .await
            .expect("created");
        let id = handle.id().expect("its row is written");
        let store = install.store_again().await;
        assert!(
            store.lock_session(id).is_err(),
            "with {named}, the open session holds its lock"
        );
        assert_eq!(
            manager.observers_for_test().await,
            1,
            "with {named}, the session follows the client, or this proves nothing"
        );
        let tools = within(handle.tools()).await.expect("the tools");
        assert!(
            tools.iter().any(|tool| tool.name == "agent_spawn"),
            "with {named}, the tool holding the session's cells is registered, or this proves \
             nothing"
        );
        assert_eq!(
            tools.iter().any(|tool| tool.name == "mcp__srv__a"),
            !servers.is_empty(),
            "with {named}, the server's tools are the session's, or this proves nothing"
        );
        drop(handle);
        drop(first);
        freed.push((named, lock_is_free(&store, id).await));
        drop(manager);
    }
    assert_eq!(
        freed,
        [("no server", true), ("a server", true)],
        "each session let go of its lock"
    );
}

/// An opening that fails answers every command sent while it ran with its own failure, and lets
/// go of the lock it took: here the row names a profile the configuration no longer has, which is
/// refused after the lock is taken.
#[tokio::test(start_paused = true)]
async fn commands_sent_during_an_opening_that_fails_are_each_answered_with_its_failure() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let id = stored(&install, &runtime).await;
    store
        .update_session(id, SessionPatch {
            profile: Some("gone".to_string()),
            ..SessionPatch::default()
        })
        .await
        .expect("the row names another profile");

    let handle = runtime.session(id);
    let status = handle.status();
    let start = handle.start(says("hello"));
    let set = handle.set(SettingChange::Title(Some("a title".to_string())));
    let release = handle.release(Undelivered::Stay);
    let is_the_failure = |error: &MekaError| matches!(error, MekaError::ProfileNotConfigured { name, .. } if name == "gone");
    let status = within(status).await.expect_err("refused");
    assert!(is_the_failure(&status), "{status:?}");
    let start = within(start).await.expect_err("refused");
    assert!(is_the_failure(&start), "{start:?}");
    let set = within(set).await.expect_err("refused");
    assert!(is_the_failure(&set), "{set:?}");
    let released = within(release).await.expect("a release is never refused");
    assert!(released.outcomes.is_empty());
    assert_eq!(runtime.registered_for_test(), 0, "nothing is registered");
    assert!(
        store.lock_session(id).is_ok(),
        "and the lock the opening took is free"
    );
}

/// Each session runs on its own script: two sessions' turns ask their own providers, and each
/// conversation holds its own answer.
#[tokio::test(start_paused = true)]
async fn two_sessions_scripts_do_not_mix() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let first = stored(&install, &runtime).await;
    let second = stored(&install, &runtime).await;
    let first_provider = scripts.give(first, vec![text_round("from the first")]);
    let second_provider = scripts.give(second, vec![text_round("from the second")]);

    run_a_turn(&runtime.session(first), "hello").await;
    run_a_turn(&runtime.session(second), "hello").await;
    assert_eq!(first_provider.streams().len(), 1);
    assert_eq!(second_provider.streams().len(), 1);
    for (id, answer) in [(first, "from the first"), (second, "from the second")] {
        let conversation = store
            .load_conversation(id)
            .await
            .expect("the conversation")
            .conversation;
        assert_eq!(conversation.last_assistant_text().as_deref(), Some(answer));
    }
}

/// Watching never opens a session: one stored and not open here is refused as not loaded, which
/// HTTP answers 409, and stays dormant; once it is open, the same call attaches.
#[tokio::test(start_paused = true)]
async fn observing_a_session_that_is_not_open_here_is_refused_as_not_loaded() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let id = stored(&install, &runtime).await;

    let refused = within(runtime.observe(id, Observer::default()))
        .await
        .expect_err("not open here");
    assert!(
        matches!(refused, MekaError::SessionNotLoaded(found) if found == id),
        "{refused:?}"
    );
    assert_eq!(refused.kind(), ErrorKind::SessionNotLoaded);
    assert!(runtime.resident(id).is_none(), "and nothing was opened");

    within(runtime.session(id).status()).await.expect("opened");
    within(runtime.observe(id, Observer::default()))
        .await
        .expect("an open session is watched");
}

/// Observing a session whose opening here is in flight, and then fails, is refused as not loaded:
/// a session that never opened is not resident, and why it could not open is its opener's answer.
#[tokio::test(start_paused = true)]
async fn observing_a_session_whose_opening_fails_is_refused_as_not_loaded() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let id = stored(&install, &runtime).await;
    lose_its_profile(&store, id).await;

    let opening = runtime.session(id);
    let observed = runtime.observe(id, Observer::default());
    let refused = within(opening.status()).await;
    assert!(
        matches!(&refused, Err(MekaError::ProfileNotConfigured { .. })),
        "{refused:?}"
    );
    let refused = within(observed).await.expect_err("never opened");
    assert!(
        matches!(refused, MekaError::SessionNotLoaded(found) if found == id),
        "{refused:?}"
    );
}

/// The answers a session is created with are stored in `capabilities_json` under the names of the
/// HTTP API's capabilities, field for field and default for default, and read back as they were
/// written.
#[tokio::test(start_paused = true)]
async fn a_session_s_answers_are_stored_as_the_http_api_stores_its_capabilities() {
    const STORED: &str = "{\"supports_reasoning_stream\":true,\"supports_permission_prompts\":\
                          false,\"answers_prompts_on_return\":true,\"supports_elicitation\":true}";
    let answers = ClientAnswers {
        approvals: false,
        elicitations: true,
        on_return: true,
        shows_reasoning: true,
    };
    let id = Uuid::new_v4();
    assert_eq!(stored_answers_json(&answers), STORED);
    assert_eq!(stored_answers(Some(STORED), id), answers);
    // HTTP's defaults: a client that declares nothing takes approvals and nothing else.
    let defaults = ClientAnswers {
        approvals: true,
        elicitations: false,
        on_return: false,
        shows_reasoning: false,
    };
    for stored in [None, Some("{}"), Some("not json")] {
        assert_eq!(stored_answers(stored, id), defaults, "{stored:?}");
    }

    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let handle = within(runtime.create(NewSession {
        answers,
        ..install.session()
    }))
    .await
    .expect("created");
    let row = store
        .session_info(handle.id().expect("its row is written"))
        .await
        .expect("the row reads")
        .expect("the row");
    assert_eq!(row.capabilities_json.as_deref(), Some(STORED));
}

/// A row's answers that lack a flag this build writes are no record it wrote, and are read as a
/// record that cannot be read is, a client's that declared nothing, never in part: the flags the
/// row does name would otherwise run the session beside defaults nobody chose. The migration
/// module gives a row an older build wrote every flag before any reader sees it.
#[test]
fn answers_lacking_a_flag_are_not_read_in_part() {
    let partial = r#"{"supports_reasoning_stream":true,"supports_permission_prompts":false}"#;
    assert!(read_answers(Some(partial)).is_err());
    assert_eq!(
        stored_answers(Some(partial), Uuid::new_v4()),
        declared_nothing()
    );
    assert_eq!(declared_nothing(), ClientAnswers {
        approvals: true,
        elicitations: false,
        on_return: false,
        shows_reasoning: false,
    });
}

/// A row whose answers cannot be read is read as a client's that declared nothing, and warned of
/// where a session opens on it, not where its record is read.
#[tokio::test(start_paused = true)]
async fn answers_that_cannot_be_read_are_warned_of_where_a_session_opens_alone() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let id = stored(&install, &runtime).await;
    store
        .run_sql_for_test(&format!(
            "UPDATE sessions SET capabilities_json = 'not json' WHERE id = '{id}'"
        ))
        .await;
    let declared_nothing = ClientAnswers {
        approvals: true,
        ..ClientAnswers::default()
    };
    let logs = meka_base::streams::capture::capture_logs(tracing::Level::INFO);

    assert_eq!(
        recorded_answers(Some(&row(&store, id).await)),
        declared_nothing
    );
    assert!(
        !logs.logged().contains("failed to parse the capabilities"),
        "{}",
        logs.logged()
    );
    let parts = within(opened(&runtime, id, OpenOptions::default()))
        .await
        .expect("opens");
    assert_eq!(parts.answers, declared_nothing);
    assert!(
        logs.logged()
            .contains(&format!("failed to parse the capabilities of session {id}")),
        "{}",
        logs.logged()
    );
}

/// A session asked for while it leaves is not handed the one leaving: it is succeeded by one that
/// opens once the lock is given up, and the end of the one before takes only its own place in the
/// registry, never its successor's.
#[tokio::test(start_paused = true)]
async fn a_session_asked_for_while_it_leaves_opens_again_once_its_lock_is_given_up() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let id = stored(&install, &runtime).await;
    // A reply that takes its time to stop, so the session is still leaving when it is asked for.
    scripts.give(id, vec![stalled()]);
    let leaving = runtime.session(id);
    within(leaving.start(says("hello")))
        .await
        .expect("admitted");
    let released = leaving.release(Undelivered::Stay);
    // Answered once the release has been served; the stalled reply keeps the session leaving.
    within(leaving.status())
        .await
        .expect("a session that is leaving answers");
    assert!(
        runtime.resident(id).is_none(),
        "a session that is leaving is not resident"
    );
    let watched = within(runtime.observe(id, Observer::default()))
        .await
        .expect_err("nor watched");
    assert!(
        matches!(watched, MekaError::SessionNotLoaded(found) if found == id),
        "{watched:?}"
    );

    let successor = runtime.session(id);
    assert!(
        !successor.is_same_session_as(&leaving),
        "a session that is leaving is not handed out"
    );
    within(released).await.expect("released");
    within(successor.status())
        .await
        .expect("the successor opens once the lock is given up");
    assert!(
        runtime
            .resident(id)
            .is_some_and(|resident| resident.is_same_session_as(&successor)),
        "the one before took only its own place with it"
    );
}

/// A session whose row its first turn writes is reached by the row's id once it is written, as
/// the session created with it, and its row holds no capabilities.
#[tokio::test(start_paused = true)]
async fn a_session_written_at_its_first_turn_is_reached_by_its_id_once_written() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let handle = within(runtime.create(NewSession {
        write_row: WriteRow::AtFirstTurn,
        ..install.session()
    }))
    .await
    .expect("created");
    assert_eq!(handle.id(), None, "no row is written before the first turn");

    run_a_turn(&handle, "hello").await;
    let id = handle.id().expect("the first turn wrote the row");
    assert!(
        runtime
            .resident(id)
            .is_some_and(|resident| resident.is_same_session_as(&handle)),
        "reached by its id"
    );
    let row = store
        .session_info(id)
        .await
        .expect("the row reads")
        .expect("the row");
    assert_eq!(row.capabilities_json, None);
}

/// A sub-agent's session is driven by its parent alone: refused before its lock is taken, so the
/// refusal is that, not that its parent holds it; and a turn its parent's call left open in it is
/// still open afterwards, and its lock free.
#[tokio::test(start_paused = true)]
async fn a_sub_agent_s_session_is_refused_before_its_lock_is_taken() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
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
    let turn = left_open(&store, child).await;
    drop(lock);

    let refused = within(runtime.session(child).status())
        .await
        .expect_err("refused");
    assert!(
        matches!(refused, MekaError::SessionNotDrivable(_)),
        "{refused:?}"
    );
    assert!(
        still_open(&store, child, turn).await,
        "nothing of it was retired"
    );
    let held = store.lock_session(child).expect("its lock is free");
    // Its parent holds it while it drives it.
    let refused = within(runtime.session(child).status())
        .await
        .expect_err("refused");
    assert!(
        matches!(refused, MekaError::SessionNotDrivable(_)),
        "{refused:?}"
    );
    drop(held);
    assert_eq!(runtime.registered_for_test(), 0);
}

/// A command sent once a failed opening has closed the session's mailbox is answered with why the
/// session never opened, as one sent before is: an id no session has, and a sub-agent's.
#[tokio::test(start_paused = true)]
async fn a_command_sent_after_a_failed_opening_is_answered_with_its_failure() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let parent = stored(&install, &runtime).await;
    let (child, lock) = runtime
        .store_for_test()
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
    for id in [Uuid::new_v4(), child] {
        let handle = runtime.session(id);
        within(handle.closed()).await;
        let refused = within(handle.attach(Observer::default()))
            .await
            .expect_err("refused");
        assert!(
            matches!(
                refused,
                MekaError::SessionNotFound(_) | MekaError::SessionNotDrivable(_)
            ),
            "{refused:?}"
        );
        assert!(
            within(handle.release(Undelivered::HandBack)).await.is_ok(),
            "a release keeps its own answer"
        );
    }
}

/// Why a session never opened outlasts a poll the task's budget puts off: the answer is in, the
/// task has used its turn, and the poll made again still says the opening's failure.
#[tokio::test(start_paused = true)]
async fn a_failed_opening_s_answer_outlasts_a_poll_that_is_put_off() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let handle = runtime.session(Uuid::new_v4());
    within(handle.closed()).await;
    let refused = tokio::spawn(async move {
        let mut attach = std::pin::pin!(handle.attach(Observer::default()));
        while tokio::task::coop::has_budget_remaining() {
            tokio::task::coop::consume_budget().await;
        }
        let put_off = std::future::poll_fn(|context| {
            std::task::Poll::Ready(Future::poll(attach.as_mut(), context).is_pending())
        })
        .await;
        assert!(put_off, "a task out of budget has its poll put off");
        attach.await
    });
    let refused = within(refused)
        .await
        .expect("the task")
        .expect_err("refused");
    assert!(
        matches!(refused, MekaError::SessionNotFound(_)),
        "{refused:?}"
    );
}

/// What a run asks for that the installation does not have, and a row with no directory and no
/// fallback, are refused before anything is written: the row as it was, a turn the last holder
/// left open still open.
#[tokio::test(start_paused = true)]
async fn what_a_run_asks_that_the_installation_lacks_is_refused_before_anything_is_touched() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let id = stored(&install, &runtime).await;
    let turn = left_open(&store, id).await;
    let before = row(&store, id).await;
    let untouched = |after: &SessionSummary| {
        after.permission == before.permission
            && after.profile == before.profile
            && after.project == before.project
            && after.updated_at == before.updated_at
    };

    for (options, refusal) in [
        (
            OpenOptions {
                level: Some(Permission::Unrestricted),
                ..OpenOptions::default()
            },
            "a level not enabled",
        ),
        (
            OpenOptions {
                profile: Some("missing".to_string()),
                ..OpenOptions::default()
            },
            "a profile not configured",
        ),
        (
            OpenOptions {
                project: Some("missing".to_string()),
                ..OpenOptions::default()
            },
            "a project the store lacks",
        ),
    ] {
        let refused = within(runtime.session_with(id, options).status())
            .await
            .expect_err(refusal);
        assert!(
            matches!(
                (&refused, refusal),
                (MekaError::DisabledLevel { .. }, "a level not enabled")
                    | (
                        MekaError::ProfileNotConfigured { .. },
                        "a profile not configured"
                    )
                    | (
                        MekaError::UnknownProject { .. },
                        "a project the store lacks"
                    )
            ),
            "{refusal}: {refused:?}"
        );
        assert!(
            untouched(&row(&store, id).await),
            "{refusal}: the row moved"
        );
        assert!(
            still_open(&store, id, turn).await,
            "{refusal}: the turn was retired"
        );
    }

    store
        .run_sql_for_test(&format!(
            "UPDATE sessions SET working_directory = NULL WHERE id = '{id}'"
        ))
        .await;
    let refused = within(
        runtime
            .session_with(id, OpenOptions {
                profile: Some("other-profile".to_string()),
                ..OpenOptions::default()
            })
            .status(),
    )
    .await
    .expect_err("no directory to open in");
    assert!(matches!(refused, MekaError::Usage(_)), "{refused:?}");
    assert!(untouched(&row(&store, id).await), "the row moved");
    assert!(still_open(&store, id, turn).await, "the turn was retired");
    assert!(store.lock_session(id).is_ok());
}

/// A session opens at the level its run asks for, else at the one its row records, else, for a
/// recorded one the configuration no longer enables, at the configured one. The level asked for
/// is on the row afterwards, and not when the opening is refused.
#[tokio::test(start_paused = true)]
async fn a_session_opens_at_the_level_asked_else_the_recorded_one_else_the_configured_one() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let id = stored(&install, &runtime).await;
    let level_after = |options: OpenOptions| {
        let runtime = runtime.clone();
        async move {
            let handle = runtime.session_with(id, options);
            let status = within(handle.status()).await.expect("opens");
            within(handle.release(Undelivered::Stay))
                .await
                .expect("released");
            status.record.settings.level
        }
    };

    store
        .update_session(id, SessionPatch {
            permission: Some(Permission::Workspace),
            ..SessionPatch::default()
        })
        .await
        .expect("recorded");
    assert_eq!(
        level_after(OpenOptions::default()).await,
        Permission::Workspace
    );
    assert_eq!(
        level_after(OpenOptions {
            level: Some(Permission::Read),
            ..OpenOptions::default()
        })
        .await,
        Permission::Read
    );
    assert_eq!(row(&store, id).await.permission, Some(Permission::Read));
    store
        .update_session(id, SessionPatch {
            permission: Some(Permission::Unrestricted),
            ..SessionPatch::default()
        })
        .await
        .expect("recorded");
    assert_eq!(level_after(OpenOptions::default()).await, Permission::Read);

    store
        .update_session(id, SessionPatch {
            permission: Some(Permission::Read),
            profile: Some("gone".to_string()),
            ..SessionPatch::default()
        })
        .await
        .expect("recorded");
    within(
        runtime
            .session_with(id, OpenOptions {
                level: Some(Permission::Workspace),
                ..OpenOptions::default()
            })
            .status(),
    )
    .await
    .expect_err("its profile is gone");
    assert_eq!(
        row(&store, id).await.permission,
        Some(Permission::Read),
        "a refused opening writes no level"
    );
}

/// The profile and the project a run asks for are on the row afterwards, and what the session
/// runs on.
#[tokio::test(start_paused = true)]
async fn the_profile_and_the_project_a_run_asks_for_are_written_and_run_on() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let id = stored(&install, &runtime).await;
    store.add_project("rendering").await.expect("a project");

    let status = within(
        runtime
            .session_with(id, OpenOptions {
                profile: Some("other-profile".to_string()),
                project: Some("rendering".to_string()),
                ..OpenOptions::default()
            })
            .status(),
    )
    .await
    .expect("opens");
    assert_eq!(status.record.settings.profile, "other-profile");
    assert_eq!(status.record.settings.project.as_deref(), Some("rendering"));
    let row = row(&store, id).await;
    assert_eq!(row.profile, "other-profile");
    assert_eq!(row.project, "rendering");
}

/// A session opens in the directory its row records; in the fallback when the recorded one is
/// gone, or when none is recorded.
#[tokio::test(start_paused = true)]
async fn a_session_opens_in_its_recorded_directory_else_the_fallback() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let id = stored(&install, &runtime).await;
    let fallback = install.root.path().join("fallback");
    std::fs::create_dir_all(&fallback).expect("the fallback");
    let directory = |runtime: &Runtime| {
        let handle = runtime.session_with(id, OpenOptions {
            fallback_directory: Some(fallback.clone()),
            ..OpenOptions::default()
        });
        async move {
            let status = within(handle.status()).await.expect("opens");
            within(handle.release(Undelivered::Stay))
                .await
                .expect("released");
            status.record.settings.directory
        }
    };

    // As Meka records it, which resolves a temporary directory that is a symlink, as macOS's is.
    assert_eq!(
        directory(&runtime).await,
        meka_base::workspace::canonical_for_test(install.work())
    );
    store
        .update_session(id, SessionPatch {
            cwd: Some(install.root.path().join("gone")),
            ..SessionPatch::default()
        })
        .await
        .expect("recorded");
    assert_eq!(directory(&runtime).await, fallback);
    store
        .run_sql_for_test(&format!(
            "UPDATE sessions SET working_directory = NULL WHERE id = '{id}'"
        ))
        .await;
    assert_eq!(directory(&runtime).await, fallback);
}

/// An opening that names no fallback opens a session whose row records no directory in the
/// process's default one, and one whose recorded directory is gone in that one as recorded.
#[tokio::test(start_paused = true)]
async fn an_opening_without_a_fallback_takes_the_default_directory_only_for_a_row_with_none() {
    let install = Install::new();
    let scripts = Scripts::new();
    let default = install.root.path().join("default");
    std::fs::create_dir_all(&default).expect("the default directory");
    let runtime = install
        .runtime_with(&scripts, RuntimeSettings {
            default_directory: Some(default.clone()),
            ..settings()
        })
        .await;
    let store = runtime.store_for_test();
    let id = stored(&install, &runtime).await;
    let directory = |runtime: &Runtime| {
        let handle = runtime.session(id);
        async move {
            let status = within(handle.status()).await.expect("opens");
            within(handle.release(Undelivered::Stay))
                .await
                .expect("released");
            status.record.settings.directory
        }
    };

    let gone = install.root.path().join("gone");
    store
        .update_session(id, SessionPatch {
            cwd: Some(gone.clone()),
            ..SessionPatch::default()
        })
        .await
        .expect("recorded");
    assert_eq!(directory(&runtime).await, gone);
    store
        .run_sql_for_test(&format!(
            "UPDATE sessions SET working_directory = NULL WHERE id = '{id}'"
        ))
        .await;
    assert_eq!(directory(&runtime).await, default);
}

/// An opening's own fallback is ahead of the process's default directory: a row that records no
/// directory, opened with a fallback while a default is set, opens in the fallback.
#[tokio::test(start_paused = true)]
async fn an_opening_s_fallback_is_ahead_of_the_default_directory() {
    let install = Install::new();
    let scripts = Scripts::new();
    let default = install.root.path().join("default");
    let fallback = install.root.path().join("fallback");
    for directory in [&default, &fallback] {
        std::fs::create_dir_all(directory).expect("a directory");
    }
    let runtime = install
        .runtime_with(&scripts, RuntimeSettings {
            default_directory: Some(default),
            ..settings()
        })
        .await;
    let store = runtime.store_for_test();
    let id = stored(&install, &runtime).await;
    store
        .run_sql_for_test(&format!(
            "UPDATE sessions SET working_directory = NULL WHERE id = '{id}'"
        ))
        .await;
    let handle = runtime.session_with(id, OpenOptions {
        fallback_directory: Some(fallback.clone()),
        ..OpenOptions::default()
    });
    let status = within(handle.status()).await.expect("opens");
    assert_eq!(status.record.settings.directory, fallback);
}

/// A session's roots are the run's when it gives them, else the row's; what it reads beyond them
/// is what the run gives.
#[tokio::test(start_paused = true)]
async fn a_session_s_roots_are_the_run_s_else_the_row_s() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let id = stored(&install, &runtime).await;
    let recorded = install.root.path().join("recorded");
    let given = install.root.path().join("given");
    let readable = install.root.path().join("readable");
    store
        .update_session(id, SessionPatch {
            roots: Some(vec![recorded.clone()]),
            ..SessionPatch::default()
        })
        .await
        .expect("recorded");

    let parts = within(opened(&runtime, id, OpenOptions {
        readable_roots: Some(vec![readable.clone()]),
        ..OpenOptions::default()
    }))
    .await
    .expect("opens");
    assert_eq!(parts.settings.roots, vec![recorded]);
    assert_eq!(parts.agent.cells().read_only_roots.get(), vec![readable]);
    drop(parts);
    let parts = within(opened(&runtime, id, OpenOptions {
        roots: Some(vec![given.clone()]),
        ..OpenOptions::default()
    }))
    .await
    .expect("opens");
    assert_eq!(parts.settings.roots, vec![given]);
}

/// A new session's tools reach the run's roots beside the ones asked of it, and only those asked
/// are its settings' and its row's, whenever its row is written: the row written now records them,
/// and the row its first turn writes records none.
#[tokio::test(start_paused = true)]
async fn a_new_session_records_its_roots_and_reaches_the_run_s_beside_them() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let asked = install.root.path().join("asked");
    let run = install.root.path().join("run");
    let new = NewSession {
        roots: vec![asked.clone()],
        run_roots: vec![run.clone()],
        ..install.session()
    };

    let parts = within(created(&runtime, new.clone()))
        .await
        .expect("created");
    assert_eq!(parts.agent.cells().roots.get(), vec![
        asked.clone(),
        run.clone()
    ]);
    assert_eq!(parts.settings.roots, vec![asked.clone()]);
    let id = parts.agent.session_id().expect("its row is written now");
    assert_eq!(row(&store, id).await.additional_roots, vec![asked.clone()]);
    drop(parts);

    let handle = within(runtime.create(new.clone())).await.expect("created");
    let record = within(handle.status()).await.expect("serves").record;
    assert_eq!(record.settings.roots, vec![asked.clone()]);
    assert_eq!(record.row.expect("written now").additional_roots, vec![
        asked.clone()
    ]);

    scripts.give_unwritten(vec![text_round("done")]);
    let unwritten = within(runtime.create(NewSession {
        write_row: WriteRow::AtFirstTurn,
        ..new
    }))
    .await
    .expect("created");
    run_a_turn(&unwritten, "hello").await;
    let record = within(unwritten.status()).await.expect("serves").record;
    assert_eq!(record.settings.roots, vec![asked]);
    assert_eq!(
        record
            .row
            .expect("written at its first turn")
            .additional_roots,
        Vec::<PathBuf>::new()
    );
}

/// A stored session's tools reach the run's roots beside the recorded ones or those given in
/// their place, and neither its settings nor its row hold the run's.
#[tokio::test(start_paused = true)]
async fn an_opened_session_reaches_the_run_s_roots_and_records_none() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let id = stored(&install, &runtime).await;
    let recorded = install.root.path().join("recorded");
    let given = install.root.path().join("given");
    let run = install.root.path().join("run");
    store
        .update_session(id, SessionPatch {
            roots: Some(vec![recorded.clone()]),
            ..SessionPatch::default()
        })
        .await
        .expect("recorded");

    let parts = within(opened(&runtime, id, OpenOptions {
        run_roots: vec![run.clone()],
        ..OpenOptions::default()
    }))
    .await
    .expect("opens");
    assert_eq!(parts.agent.cells().roots.get(), vec![
        recorded.clone(),
        run.clone()
    ]);
    assert_eq!(parts.settings.roots, vec![recorded.clone()]);
    drop(parts);
    let parts = within(opened(&runtime, id, OpenOptions {
        roots: Some(vec![given.clone()]),
        run_roots: vec![run.clone()],
        ..OpenOptions::default()
    }))
    .await
    .expect("opens");
    assert_eq!(parts.agent.cells().roots.get(), vec![given.clone(), run]);
    assert_eq!(parts.settings.roots, vec![given]);
    drop(parts);
    assert_eq!(row(&store, id).await.additional_roots, vec![recorded]);
}

/// An opening with a workspace runs in it whatever the row and the fallback say, and records it;
/// roots given too stand in for its roots in this run alone, and the run's are added to those.
#[tokio::test(start_paused = true)]
async fn an_opening_runs_in_the_workspace_it_records() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let id = stored(&install, &runtime).await;
    let elsewhere = install.root.path().join("elsewhere");
    let fallback = install.root.path().join("fallback");
    for directory in [&elsewhere, &fallback] {
        std::fs::create_dir_all(directory).expect("a directory");
    }
    let elsewhere = meka_base::workspace::canonical_for_test(&elsewhere);
    let recorded = install.root.path().join("recorded");
    let workspace = Workspace {
        directory: elsewhere.clone(),
        roots: vec![recorded.clone()],
    };

    let handle = runtime.session_with(id, OpenOptions {
        workspace: Some(workspace.clone()),
        fallback_directory: Some(fallback.clone()),
        ..OpenOptions::default()
    });
    let settings = within(handle.status())
        .await
        .expect("opens")
        .record
        .settings;
    assert_eq!(settings.directory, elsewhere);
    assert_eq!(settings.roots, vec![recorded.clone()]);
    let written = row(&store, id).await;
    assert_eq!(written.cwd.as_ref(), Some(&elsewhere));
    assert_eq!(written.additional_roots, vec![recorded.clone()]);
    within(handle.release(Undelivered::Stay))
        .await
        .expect("released");

    let given = install.root.path().join("given");
    let run = install.root.path().join("run");
    let moved = Workspace {
        directory: meka_base::workspace::canonical_for_test(&fallback),
        roots: vec![install.root.path().join("moved")],
    };
    let parts = within(opened(&runtime, id, OpenOptions {
        workspace: Some(moved.clone()),
        roots: Some(vec![given.clone()]),
        run_roots: vec![run.clone()],
        ..OpenOptions::default()
    }))
    .await
    .expect("opens");
    assert_eq!(parts.settings.directory, moved.directory);
    assert_eq!(parts.settings.roots, vec![given.clone()]);
    assert_eq!(parts.agent.cells().roots.get(), vec![given, run]);
    drop(parts);
    let written = row(&store, id).await;
    assert_eq!(written.cwd, Some(moved.directory));
    assert_eq!(written.additional_roots, moved.roots);
}

/// An opening its engine's build refuses writes neither the workspace nor the level it asked for.
/// The intake opened after the build can refuse too, which nothing here can make it do.
#[tokio::test(start_paused = true)]
async fn a_refused_opening_writes_no_workspace() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let id = stored(&install, &runtime).await;
    let before = row(&store, id).await;
    let elsewhere = install.root.path().join("elsewhere");
    std::fs::create_dir_all(&elsewhere).expect("a directory");
    // Two tools of one name: every engine this runtime builds is refused as it registers them.
    let refusing = install
        .open_with_tools(&scripts, Serves::Held, settings(), vec![
            Arc::new(crate::session::tests::Echo),
            Arc::new(crate::session::tests::Echo),
        ])
        .await
        .runtime;

    let refused = within(
        refusing
            .session_with(id, OpenOptions {
                level: Some(Permission::Workspace),
                workspace: Some(Workspace {
                    directory: elsewhere,
                    roots: vec![install.root.path().join("recorded")],
                }),
                ..OpenOptions::default()
            })
            .status(),
    )
    .await
    .expect_err("its engine is refused");
    assert!(
        matches!(refused, MekaError::ToolRegistration { .. }),
        "{refused:?}"
    );
    let after = row(&store, id).await;
    assert_eq!(after.cwd, before.cwd);
    assert_eq!(after.additional_roots, before.additional_roots);
    assert_eq!(after.permission, before.permission);
}

/// A workspace whose directory is not one is refused before the session's lock is asked for: as
/// itself while another process holds the session, and with nothing written.
#[tokio::test(start_paused = true)]
async fn a_workspace_that_is_no_directory_is_refused_before_the_lock() {
    let install = Install::new();
    let scripts = Scripts::new();
    let holder = install.runtime(&scripts).await;
    let store = holder.store_for_test();
    let id = stored(&install, &holder).await;
    within(holder.session(id).status()).await.expect("held");
    let before = row(&store, id).await;
    let other = install.runtime(&scripts).await;

    let refused = within(
        other
            .session_with(id, OpenOptions {
                workspace: Some(Workspace {
                    directory: install.root.path().join("gone"),
                    roots: Vec::new(),
                }),
                ..OpenOptions::default()
            })
            .status(),
    )
    .await
    .expect_err("no directory");
    assert!(
        matches!(&refused, MekaError::Usage(message) if message.contains("does not exist")),
        "{refused:?}"
    );
    let after = row(&store, id).await;
    assert_eq!(after.cwd, before.cwd);
    assert_eq!(after.updated_at, before.updated_at);
}

/// A workspace and a level the row already records are not written again, so the opening does
/// not move the session in a listing.
#[tokio::test(start_paused = true)]
async fn a_workspace_the_row_already_records_writes_nothing() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let id = stored(&install, &runtime).await;
    let before = row(&store, id).await;
    tokio::time::advance(Duration::from_secs(60)).await;

    let handle = runtime.session_with(id, OpenOptions {
        level: Some(before.permission.expect("a level")),
        workspace: Some(Workspace {
            directory: before.cwd.clone().expect("a directory"),
            roots: before.additional_roots.clone(),
        }),
        ..OpenOptions::default()
    });
    within(handle.status()).await.expect("opens");
    assert_eq!(row(&store, id).await.updated_at, before.updated_at);
}

/// A session already resident here is handed out as it is: the workspace an opening would record
/// is asked of nothing.
#[tokio::test(start_paused = true)]
async fn a_session_resident_here_is_handed_out_whatever_workspace_is_asked() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let id = stored(&install, &runtime).await;
    let resident = runtime.session(id);
    let directory = within(resident.status())
        .await
        .expect("opens")
        .record
        .settings
        .directory;
    let elsewhere = install.root.path().join("elsewhere");
    std::fs::create_dir_all(&elsewhere).expect("a directory");

    let handle = runtime.session_with(id, OpenOptions {
        workspace: Some(Workspace {
            directory: elsewhere,
            roots: vec![install.root.path().join("recorded")],
        }),
        ..OpenOptions::default()
    });
    let settings = within(handle.status())
        .await
        .expect("serves")
        .record
        .settings;
    assert_eq!(settings.directory, directory);
    assert!(settings.roots.is_empty());
    assert_eq!(row(&store, id).await.cwd, Some(directory));
}

/// A session's status says the reasoning effort its requests carry, read as it is asked, so a
/// change of profile shows, and how many instructions files it was built with.
#[tokio::test(start_paused = true)]
async fn a_session_s_status_says_its_effort_and_its_instructions_files() {
    let install = Install::configured(
        "default_profile = \"test-profile\"\n\n[accounts.test]\nbackend = \
         \"openai-chat-completions\"\nbase_url = \"http://127.0.0.1:9/\"\n\n\
         [profiles.test-profile]\naccount = \"test\"\nmodel = \"test-model\"\neffort = \"high\"\n\n\
         [profiles.other-profile]\naccount = \"test\"\nmodel = \"other-model\"\neffort = \"low\"\n\n\
         [permissions]\ndefault = \"read\"\nenabled = [\"read\", \"workspace\"]\n\n\
         [instructions]\nfiles = [\"NOTES.md\", \"RULES.md\", \"ABSENT.md\"]\n",
    );
    for file in ["NOTES.md", "RULES.md"] {
        std::fs::write(install.work().join(file), "Be brief.\n").expect("an instructions file");
    }
    let runtime = install.runtime_on_its_profiles().await;
    runtime
        .store_for_test()
        .token_store()
        .save_account_credential("test", &meka_store::AuthCredential::ApiKey("k".into()))
        .await
        .expect("a credential");

    let handle = within(runtime.create(install.session()))
        .await
        .expect("created");
    let status = within(handle.status()).await.expect("serves");
    assert_eq!(status.effort.as_deref(), Some("high"));
    assert_eq!(status.instructions_files, 2);
    within(handle.set(SettingChange::Profile("other-profile".to_string())))
        .await
        .expect("moved");
    let status = within(handle.status()).await.expect("serves");
    assert_eq!(status.effort.as_deref(), Some("low"));
    assert_eq!(status.instructions_files, 2);

    let elsewhere = install.root.path().join("elsewhere");
    std::fs::create_dir_all(&elsewhere).expect("a directory");
    std::fs::write(elsewhere.join("RULES.md"), "Be brief.\n").expect("an instructions file");
    let handle = within(runtime.create(NewSession {
        directory: elsewhere,
        ..install.session()
    }))
    .await
    .expect("created");
    let status = within(handle.status()).await.expect("serves");
    assert_eq!(status.instructions_files, 1);
}

/// Who answers a session's prompts is what the run says, when it says it, and is never written to
/// the row; else what the row records.
#[tokio::test(start_paused = true)]
async fn a_session_s_answers_are_the_run_s_else_the_row_s() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let recorded = ClientAnswers {
        approvals: true,
        elicitations: false,
        on_return: true,
        shows_reasoning: false,
    };
    let handle = within(runtime.create(NewSession {
        answers: recorded,
        ..install.session()
    }))
    .await
    .expect("created");
    let id = handle.id().expect("its row is written");
    within(handle.release(Undelivered::Stay))
        .await
        .expect("released");
    let written = row(&store, id).await.capabilities_json;

    let parts = within(opened(&runtime, id, OpenOptions {
        answers: Some(ClientAnswers::default()),
        ..OpenOptions::default()
    }))
    .await
    .expect("opens");
    assert_eq!(parts.answers, ClientAnswers::default());
    drop(parts);
    assert_eq!(row(&store, id).await.capabilities_json, written);
    let parts = within(opened(&runtime, id, OpenOptions::default()))
        .await
        .expect("opens");
    assert_eq!(parts.answers, recorded);
}

/// A stored session opens with what its rows hold: its conversation, the title a person set, its
/// pin, its approvals switch, its stored answers and its checklist; and it holds its lock for as
/// long as it is resident.
#[tokio::test(start_paused = true)]
async fn a_stored_session_opens_with_what_its_rows_hold_and_holds_its_lock() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let second = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let id = stored(&install, &runtime).await;
    let provider = scripts.give(id, vec![
        meka_agent::testing::checklist_call_round(
            "add-1",
            "checklist_add",
            serde_json::json!({"items": ["finish the report"]}),
        ),
        text_round("first"),
        text_round("second"),
    ]);
    let handle = runtime.session(id);
    run_a_turn(&handle, "hello").await;
    within(handle.release(Undelivered::Stay))
        .await
        .expect("released");
    store
        .update_session(id, SessionPatch {
            title: Some(Some("A title".to_string())),
            pinned: Some(true),
            approvals: Some(true),
            ..SessionPatch::default()
        })
        .await
        .expect("recorded");
    store
        .run_sql_for_test(&format!(
            "UPDATE sessions SET capabilities_json = '{{\"supports_reasoning_stream\":false,\
             \"supports_permission_prompts\":true,\"answers_prompts_on_return\":true,\
             \"supports_elicitation\":false}}' WHERE id = '{id}'"
        ))
        .await;
    let parts = within(opened(&runtime, id, OpenOptions::default()))
        .await
        .expect("opens");
    assert_eq!(parts.answers, ClientAnswers {
        approvals: true,
        elicitations: false,
        on_return: true,
        shows_reasoning: false,
    });
    let checklist = parts.agent.cells().checklist.get().items;
    assert!(
        checklist
            .iter()
            .any(|item| item.text == "finish the report"),
        "{checklist:?}"
    );
    drop(parts);

    let handle = runtime.session(id);
    let mut subscription = within(handle.attach(Observer::default()))
        .await
        .expect("attached");
    let first = within(subscription.next()).await.expect("the snapshot");
    let Event::Attached(snapshot) = &*first.event else {
        panic!("the snapshot comes first: {:?}", first.event);
    };
    assert_eq!(snapshot.session.settings.title.as_deref(), Some("A title"));
    assert!(snapshot.session.settings.pinned);
    assert!(snapshot.session.settings.approvals);
    run_a_turn(&handle, "again").await;
    let request = provider.streams().pop().expect("the second turn's request");
    assert!(
        request
            .messages
            .iter()
            .any(|message| message.role == Role::User
                && message.content.iter().any(|block| matches!(block,
                meka_base::conversation::ContentBlock::Text { text, .. } if text == "hello"))),
        "the second turn is sent the first"
    );
    let locked = within(second.session(id).status()).await;
    assert!(
        matches!(&locked, Err(MekaError::SessionLocked(found)) if *found == id),
        "{locked:?}"
    );
}

/// A session takes what its opening said before it serves anything: one attached to as it opens,
/// the attach in its mailbox before its task first runs, has the checklist its stored conversation
/// left in its first observer's snapshot, and no `Checklist` event behind it. The loop's `select`
/// is unbiased, so one opening proves nothing: enough of them that a loop serving the attach first
/// does so at least once.
#[tokio::test(start_paused = true)]
async fn a_session_s_first_snapshot_holds_the_checklist_its_opening_said() {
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
    within(handle.release(Undelivered::Stay))
        .await
        .expect("released");

    for opening in 0..32 {
        let handle = runtime.session(id);
        let mut subscription = within(handle.attach(Observer::default()))
            .await
            .expect("attached");
        let first = within(subscription.next()).await.expect("the snapshot");
        let Event::Attached(snapshot) = &*first.event else {
            panic!("the snapshot comes first: {:?}", first.event);
        };
        assert!(
            snapshot
                .checklist
                .iter()
                .any(|item| item.text == "finish the report"),
            "opening {opening}: {:?}",
            snapshot.checklist
        );
        within(handle.release(Undelivered::Stay))
            .await
            .expect("released");
        while let Some(published) = within(subscription.next()).await {
            assert!(
                !matches!(&*published.event, Event::Checklist(_)),
                "opening {opening}: the checklist is told behind the snapshot"
            );
        }
    }
}

/// `create` refuses what the installation lacks before it writes anything, and a session created
/// with no profile named runs on the catalog's default as the process serves it now.
#[tokio::test(start_paused = true)]
async fn create_refuses_before_writing_and_takes_the_default_the_catalog_serves_now() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let nothing_written = |what: &str| {
        let store = store.clone();
        let runtime = runtime.clone();
        let what = what.to_string();
        async move {
            assert_eq!(
                store.last_session_id(None).await.expect("reads"),
                None,
                "{what}: a row was written"
            );
            assert_eq!(runtime.registered_for_test(), 0, "{what}: an entry is left");
        }
    };

    let refused = refusal_of(
        within(runtime.create(NewSession {
            level: Permission::Unrestricted,
            ..install.session()
        }))
        .await,
    );
    assert!(
        matches!(refused, MekaError::DisabledLevel { .. }),
        "{refused:?}"
    );
    nothing_written("a level not enabled").await;
    let refused = refusal_of(
        within(runtime.create(NewSession {
            project: Some("missing".to_string()),
            ..install.session()
        }))
        .await,
    );
    assert!(
        matches!(refused, MekaError::UnknownProject { .. }),
        "{refused:?}"
    );
    nothing_written("a project the store lacks").await;
    install.serve(
        &runtime,
        &CONFIG.replace("default_profile = \"test-profile\"\n", ""),
    );
    let refused = refusal_of(within(runtime.create(install.session())).await);
    assert!(
        matches!(refused, MekaError::ProfileUnselected(_)),
        "{refused:?}"
    );
    nothing_written("no default").await;

    install.serve(
        &runtime,
        &CONFIG.replace(
            "default_profile = \"test-profile\"",
            "default_profile = \"other-profile\"",
        ),
    );
    let root = install.root.path().join("root");
    let handle = within(runtime.create(NewSession {
        roots: vec![root.clone()],
        ..install.session()
    }))
    .await
    .expect("created");
    let status = within(handle.status()).await.expect("serves");
    assert_eq!(status.record.settings.profile, "other-profile");
    let row = row(&store, handle.id().expect("its row is written")).await;
    assert_eq!(row.additional_roots, vec![root]);
}

/// A call that holds a store's one connection until it is let go: every call handed over after it
/// waits behind it.
struct StoreHold {
    call: std::pin::Pin<Box<dyn Future<Output = ()> + Send>>,
    /// Answered as the connection's thread takes the call, with the ids of the session rows then.
    taken: Option<tokio::sync::oneshot::Receiver<Vec<String>>>,
    let_go: std::sync::mpsc::Sender<()>,
}

impl StoreHold {
    /// A hold handed to `store`'s connection now, behind every call handed over before it.
    async fn hand_over(store: &Store) -> Self {
        let (take, taken) = tokio::sync::oneshot::channel();
        let (let_go, waits) = std::sync::mpsc::channel::<()>();
        let store = store.clone();
        let mut call: std::pin::Pin<Box<dyn Future<Output = ()> + Send>> = Box::pin(async move {
            store
                .call_for_test(move |connection| {
                    let mut rows = connection.prepare("SELECT id FROM sessions")?;
                    let ids = rows
                        .query_map([], |row| row.get::<_, String>(0))?
                        .collect::<rusqlite::Result<Vec<_>>>()?;
                    if take.send(ids).is_err() {
                        tracing::debug!("the test stopped waiting for its hold");
                    }
                    // Let go when the test says so, or when it is gone.
                    if waits.recv().is_err() {
                        tracing::debug!("the test ended while it held the store");
                    }
                    Ok(())
                })
                .await;
        });
        // Polled once, which hands the call to the connection's thread.
        assert!(futures::poll!(call.as_mut()).is_pending(), "the hold waits");
        Self {
            call,
            taken: Some(taken),
            let_go,
        }
    }

    /// The ids of the session rows written when the connection's thread took the hold.
    async fn taken(&mut self) -> Vec<String> {
        let taken = self.taken.take().expect("asked once");
        within(taken).await.expect("the hold is taken")
    }

    /// Let the connection go, and wait for the call to end.
    async fn let_go(self) {
        self.let_go.send(()).expect("the hold waits to be let go");
        within(self.call).await;
    }
}

/// A session created with its row is found by its id from the moment the row can be read: its
/// handle is told the id ahead of the row's write. The write is held on the store's one connection,
/// which runs calls in the order they are handed over: the opening asks for its provider, claims
/// its id and hands its row's write over behind the hold with no wait between them, so the session
/// is asked for by its id while no row is written, and is the one `create` answers with.
#[tokio::test(start_paused = true)]
async fn a_session_created_with_its_row_is_found_by_its_id_before_the_row_can_be_read() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();

    let mut hold = StoreHold::hand_over(&store).await;
    assert_eq!(hold.taken().await, Vec::<String>::new());
    let mut asked_for_its_provider = std::pin::pin!(scripts.asking.notified());
    asked_for_its_provider.as_mut().enable();
    let mut pending = runtime.create(install.session());
    within(asked_for_its_provider).await;
    let told = runtime
        .process
        .registry
        .lock()
        .unwritten
        .iter()
        .find_map(|resident| resident.handle.id());
    let id = told.expect("told its id ahead of its row's write");
    assert!(
        futures::FutureExt::now_or_never(&mut pending).is_none(),
        "the row is not written yet"
    );
    let asked = runtime.session(id);
    hold.let_go().await;
    let created = within(pending).await.expect("created");
    assert!(asked.is_same_session_as(&created));
    assert_eq!(created.id(), Some(id));
    within(asked.status()).await.expect("serves");
}

/// A session that closes leaves nothing behind: the MCP client holds no registry of it, and the
/// registry no entry, after a release, after a refused opening and after a refused `create`.
#[tokio::test(start_paused = true)]
async fn a_session_that_closes_leaves_nothing_in_the_mcp_client_or_the_registry() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let manager = runtime
        .process
        .assembly
        .mcp_manager
        .clone()
        .expect("a client, always");

    let handle = within(runtime.create(install.session()))
        .await
        .expect("created");
    assert_eq!(manager.observers_for_test().await, 1);
    let id = handle.id().expect("its row is written");
    within(handle.release(Undelivered::Stay))
        .await
        .expect("released");
    assert_eq!(manager.observers_for_test().await, 0);
    assert_eq!(runtime.registered_for_test(), 0, "after a release");

    within(
        runtime
            .session_with(id, OpenOptions {
                profile: Some("missing".to_string()),
                ..OpenOptions::default()
            })
            .status(),
    )
    .await
    .expect_err("refused");
    assert_eq!(runtime.registered_for_test(), 0, "after a refused opening");
    refusal_of(
        within(runtime.create(NewSession {
            level: Permission::Unrestricted,
            ..install.session()
        }))
        .await,
    );
    assert_eq!(runtime.registered_for_test(), 0, "after a refused create");
}

/// A turn sent before its session has opened runs with the servers' tools from its first request:
/// the session's build takes what the client holds into the registry, and what the client hands
/// over once the session follows it is staged, the same listings again.
#[tokio::test(start_paused = true)]
async fn a_turn_sent_while_the_session_opens_has_the_servers_tools_in_its_first_request() {
    let install = Install::with(
        "\n[[mcp.servers]]\nname = \"srv\"\ntransport = \"stdio\"\ncommand = \"true\"\ndisabled = \
         true\n",
    );
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let manager = runtime
        .process
        .assembly
        .mcp_manager
        .clone()
        .expect("a client, always");
    crate::session::tests::publish(&manager, "srv", &["mcp__srv__a"], &[]).await;
    let id = stored(&install, &runtime).await;
    let provider = scripts.give(id, vec![text_round("ok")]);

    let handle = runtime.session(id);
    let started = handle.start(says("go"));
    within(started).await.expect("admitted");
    within(provider.streams_reach(1)).await;
    let carried: Vec<String> = provider.streams()[0]
        .tools
        .iter()
        .map(|tool| tool.name.clone())
        .collect();
    assert!(carried.contains(&"mcp__srv__a".to_string()), "{carried:?}");
}

/// Opening the process sweeps nothing: a session is spared by its lock alone, and a host sweeps
/// once it holds what it resumes. `sweep_expired` deletes what has expired and spares what another
/// process holds.
#[tokio::test(start_paused = true)]
async fn open_sweeps_nothing_and_sweep_expired_spares_a_session_held_elsewhere() {
    let install = Install::with("\n[session]\nretention = \"1d\"\n");
    let scripts = Scripts::new();
    let first = install.runtime(&scripts).await;
    let store = first.store_for_test();
    let expired = stored(&install, &first).await;
    let held = within(first.create(install.session()))
        .await
        .expect("created")
        .id()
        .expect("its row is written");
    for id in [expired, held] {
        store
            .run_sql_for_test(&format!(
                "UPDATE sessions SET updated_at = '2029-12-01T00:00:00+00:00' WHERE id = '{id}'"
            ))
            .await;
    }

    let second = install.runtime(&scripts).await;
    assert!(
        store.session_exists(expired).await.expect("reads"),
        "opening swept"
    );
    within(second.sweep_expired()).await.expect("swept");
    assert!(!store.session_exists(expired).await.expect("reads"));
    assert!(
        store.session_exists(held).await.expect("reads"),
        "a session held is spared"
    );
}

/// What the sandbox has to tell a person at startup comes back in what `open` answers: here a
/// backend pinned that this platform does not have.
#[cfg(target_os = "linux")]
#[tokio::test(start_paused = true)]
async fn what_the_sandbox_has_to_tell_at_startup_comes_back_from_open() {
    let install = Install::with("\n[shell]\nsandbox_backend = \"appcontainer\"\n");
    let opened = install.open(&Scripts::new(), Serves::Held).await;
    assert!(
        opened
            .warnings
            .iter()
            .any(|warning| warning.contains("no usable `read` sandbox")),
        "{:?}",
        opened.warnings
    );
}

/// What the sandbox resolved to comes back from `open` too, the value a host warns by as its
/// sessions start: the same that `open`'s own warnings were told from.
#[cfg(target_os = "linux")]
#[tokio::test(start_paused = true)]
async fn what_the_sandbox_resolved_to_comes_back_from_open() {
    let install = Install::with("\n[shell]\nsandbox_backend = \"appcontainer\"\n");
    let opened = install.open(&Scripts::new(), Serves::Held).await;
    let told = meka_base::sandbox::sandbox_warnings(
        &opened.sandbox,
        meka_base::sandbox::WarnContext::Startup,
    );
    assert!(!told.is_empty());
    assert_eq!(told, opened.warnings);
}

/// A runtime as `one_shot` and `mcp_without_servers` say, over `install`, its sessions on
/// `scripts`.
async fn opened_as(
    install: &Install,
    scripts: &Arc<Scripts>,
    one_shot: bool,
    mcp_without_servers: bool,
) -> Runtime {
    let config = ResolvedConfig::resolve(
        CliOverrides::default(),
        &Environment::default(),
        &install.directories,
    );
    Runtime::open(RuntimeSetup {
        one_shot,
        mcp_without_servers,
        serving: None,
        item_error_text: None,
        item_reason_text: None,
        config,
        clock: Clock::following_tokio_for_test(start_of_the_tests()),
        serves: Serves::Nothing,
        settings: settings(),
        providers: Some(scripts.factory()),
        tools: Vec::new(),
    })
    .await
    .expect("the runtime opens")
    .runtime
}

/// A one-shot process says so to the model: its sessions' system prompt says the run ends with
/// the answer and asks for no approval. Any other process's does not.
#[tokio::test(start_paused = true)]
async fn a_one_shot_process_tells_its_sessions_model_that_the_run_ends_with_the_answer() {
    for one_shot in [true, false] {
        let install = Install::new();
        let scripts = Scripts::new();
        let provider = scripts.give_unwritten(vec![text_round("ok")]);
        let runtime = opened_as(&install, &scripts, one_shot, true).await;
        let handle = within(runtime.create(install.session()))
            .await
            .expect("created");
        run_a_turn(&handle, "hi").await;
        let request = provider.streams().first().expect("asked").clone();
        assert_eq!(
            request
                .system_prompt
                .contains("This run ends after your answer and cannot ask for approval."),
            one_shot,
            "{}",
            request.system_prompt
        );
    }
}

/// A process opened without an MCP client for no server holds none, as `main` holds none for a
/// one-shot with no server; one asked for it holds an empty one. Either way, with no server, a
/// session has none of MCP's tools and its model is offered neither of the two that load them.
#[tokio::test(start_paused = true)]
async fn a_process_without_an_mcp_client_offers_none_of_its_tools() {
    for held in [false, true] {
        let install = Install::new();
        let scripts = Scripts::new();
        let provider = scripts.give_unwritten(vec![text_round("ok")]);
        let runtime = opened_as(&install, &scripts, false, held).await;
        assert_eq!(runtime.assembly().mcp_manager.is_some(), held);
        let handle = within(runtime.create(install.session()))
            .await
            .expect("created");
        run_a_turn(&handle, "hi").await;
        let registered = within(handle.tools()).await.expect("the tools");
        let request = provider.streams().first().expect("asked").clone();
        let of_mcp: Vec<String> = registered
            .into_iter()
            .map(|tool| tool.name)
            .filter(|name| name.starts_with("mcp_"))
            .chain(
                request
                    .tools
                    .into_iter()
                    .map(|tool| tool.name)
                    .filter(|name| name == "tool_load" || name == "tool_search"),
            )
            .collect();
        assert!(of_mcp.is_empty(), "{of_mcp:?}");
    }
}

/// A process that serves nothing opens no turn of its own for an item left in a session's inbox;
/// one that serves the sessions it holds does.
#[tokio::test(start_paused = true)]
async fn a_process_that_serves_nothing_opens_no_turn_for_an_item_left_in_an_inbox() {
    for (serves, opens) in [(Serves::Nothing, false), (Serves::Held, true)] {
        let install = Install::new();
        let scripts = Scripts::new();
        let runtime = install.open(&scripts, serves).await.runtime;
        let id = stored(&install, &runtime).await;
        let provider = scripts.give(id, vec![text_round("read")]);
        let handle = runtime.session(id);
        within(handle.status()).await.expect("opens");
        within(handle.enqueue(crate::handle::NewInboxItem {
            class: meka_base::conversation::InboxClass::Followup,
            source: None,
            body: "a message".to_string(),
            key: None,
        }))
        .await
        .expect("left");
        // Answered once the wake that follows an item has run.
        let status = within(handle.status()).await.expect("serves");
        assert_eq!(
            matches!(status.state, crate::event::SessionState::Busy(_)),
            opens,
            "{serves:?}: {:?}",
            status.state
        );
        if opens {
            within(provider.streams_reach(1)).await;
        } else {
            assert!(provider.streams().is_empty(), "{serves:?} opened a turn");
        }
    }
}

/// Asking for a session on a tokio runtime that has shut down returns: the task dropped as it is
/// spawned takes nothing that locks the registry with it, and its place is given up after.
#[test]
fn asking_for_a_session_on_a_runtime_that_has_shut_down_returns_and_registers_nothing() {
    let tokio = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a tokio runtime");
    let install = Install::new();
    let scripts = Scripts::new();
    let (runtime, id) = tokio.block_on(async {
        let runtime = install.runtime(&scripts).await;
        let id = stored(&install, &runtime).await;
        (runtime, id)
    });
    let handle = tokio.handle().clone();
    tokio.shutdown_background();
    let new = install.session();
    let (done, finished) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _entered = handle.enter();
        drop(runtime.session(id));
        drop(runtime.create(new));
        if done.send(runtime.registered_for_test()).is_err() {
            tracing::debug!("the test stopped waiting");
        }
    });
    let left = finished
        .recv_timeout(Duration::from_secs(30))
        .expect("the calls return");
    assert_eq!(left, 0);
}

// The turns, idleness, leaving and shutdown.

/// A round that streams the start of a reply and holds the rest until `gate`, ending at once on a
/// stop.
pub(crate) fn holding(gate: &CancellationToken) -> Vec<MockEvent> {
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

/// An item for a session's inbox.
pub(crate) fn item(body: &str) -> crate::handle::NewInboxItem {
    crate::handle::NewInboxItem {
        class: meka_base::conversation::InboxClass::Followup,
        source: None,
        body: body.to_string(),
        key: None,
    }
}

/// Let `seconds` pass on the paused clock, whatever else runs in them.
pub(crate) async fn wait(seconds: u64) {
    tokio::time::sleep(Duration::from_secs(seconds)).await;
}

/// Whether session `id` has an entry in the registry, in any phase. Asks nothing of it.
pub(crate) fn registered(runtime: &Runtime, id: Uuid) -> bool {
    let mut residents = runtime.process.registry.lock();
    residents.index_written();
    residents.by_id.contains_key(&id)
}

/// Whether session `id` is gone from `runtime`: no entry, and its lock free.
async fn let_go(runtime: &Runtime, store: &Store, id: Uuid) -> bool {
    !registered(runtime, id) && lock_is_free(store, id).await
}

/// The end of the next turn `subscription` is told of.
pub(crate) async fn next_end(subscription: &mut Subscription) -> crate::event::TurnClosing {
    loop {
        let published = within(subscription.next())
            .await
            .expect("the subscription goes on");
        if let Event::Turn(TurnEvent::Ended(closing)) = &*published.event {
            return closing.clone();
        }
    }
}

/// What `subscription` was told last, once it has ended.
async fn last_event(mut subscription: Subscription) -> Arc<Event> {
    let mut last = None;
    while let Some(published) = within(subscription.next()).await {
        last = Some(published.event);
    }
    last.expect("something was told")
}

/// What `subscription` has been told and not yet read, without waiting.
fn told(subscription: &mut Subscription) -> Vec<Arc<Event>> {
    let mut told = Vec::new();
    while let Some(Some(published)) = futures::FutureExt::now_or_never(subscription.next()) {
        told.push(published.event);
    }
    told
}

/// With one slot, the first session's own second start is refused as a turn in flight, checked
/// first, and a second session's as too many turns; work waiting for the second opens once the
/// first's turn gives the slot back.
#[tokio::test(start_paused = true)]
async fn with_one_slot_a_second_start_is_too_many_turns_and_waiting_work_opens_when_it_frees() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install
        .runtime_with(&scripts, RuntimeSettings {
            max_concurrent_turns: Some(1),
            ..settings()
        })
        .await;
    let first = stored(&install, &runtime).await;
    let second = stored(&install, &runtime).await;
    let gate = CancellationToken::new();
    let holder = scripts.give(first, vec![holding(&gate)]);
    let waiter = scripts.give(second, vec![text_round("read")]);
    let running = runtime.session(first);
    let mut events = within(running.attach(Observer::default()))
        .await
        .expect("attached");
    within(running.start(says("hold"))).await.expect("admitted");
    within(holder.streams_reach(1)).await;

    let busy = within(running.start(says("again"))).await;
    assert!(
        matches!(busy, Err(MekaError::TurnInFlight { .. })),
        "{busy:?}"
    );
    let waiting = runtime.session(second);
    let refused = within(waiting.start(says("now"))).await;
    assert!(
        matches!(refused, Err(MekaError::TooManyTurns { retry_after })
            if retry_after == Duration::from_secs(1)),
        "{refused:?}"
    );
    within(waiting.enqueue(item("waiting work")))
        .await
        .expect("left");
    let status = within(waiting.status()).await.expect("serves");
    assert_eq!(status.state, crate::event::SessionState::Idle);
    assert!(waiter.streams().is_empty(), "the work waits at the cap");

    gate.cancel();
    next_end(&mut events).await;
    within(waiter.streams_reach(1)).await;
}

/// A person's start refused at the cap waits for nothing: the slot given back does not wake the
/// session it was refused on.
#[tokio::test(start_paused = true)]
async fn a_person_s_start_refused_at_the_cap_waits_for_nothing() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install
        .runtime_with(&scripts, RuntimeSettings {
            max_concurrent_turns: Some(1),
            ..settings()
        })
        .await;
    let store = runtime.store_for_test();
    let first = stored(&install, &runtime).await;
    let second = stored(&install, &runtime).await;
    let gate = CancellationToken::new();
    let holder = scripts.give(first, vec![holding(&gate)]);
    let waiter = scripts.give(second, vec![text_round("read")]);
    let running = runtime.session(first);
    let mut events = within(running.attach(Observer::default()))
        .await
        .expect("attached");
    within(running.start(says("hold"))).await.expect("admitted");
    within(holder.streams_reach(1)).await;
    let refused = runtime.session(second);
    within(refused.start(says("now")))
        .await
        .expect_err("at the cap");
    // Left by another door, which wakes nobody.
    store
        .inbox_store()
        .enqueue(
            meka_store::inbox::NewInboxItem::from_parts(
                second,
                meka_base::conversation::InboxClass::Followup,
                None,
                "left behind".to_string(),
            )
            .expect("an item"),
        )
        .await
        .expect("left");

    gate.cancel();
    next_end(&mut events).await;
    // A wake the slot sent would be served ahead of this.
    let status = within(refused.status()).await.expect("serves");
    assert_eq!(status.state, crate::event::SessionState::Idle);
    assert!(waiter.streams().is_empty(), "nothing woke the session");
}

/// After `begin_leaving` the process says it is leaving, a start is refused as leaving ahead of the
/// cap, and the turn that runs goes on to its end.
#[tokio::test(start_paused = true)]
async fn after_begin_leaving_a_start_is_refused_as_leaving_and_a_running_turn_goes_on() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install
        .runtime_with(&scripts, RuntimeSettings {
            max_concurrent_turns: Some(1),
            ..settings()
        })
        .await;
    let first = stored(&install, &runtime).await;
    let second = stored(&install, &runtime).await;
    let gate = CancellationToken::new();
    let holder = scripts.give(first, vec![holding(&gate)]);
    let running = runtime.session(first);
    let mut events = within(running.attach(Observer::default()))
        .await
        .expect("attached");
    within(running.start(says("hold"))).await.expect("admitted");
    within(holder.streams_reach(1)).await;

    assert!(!runtime.is_leaving());
    runtime.begin_leaving();
    assert!(runtime.is_leaving());
    let refused = within(runtime.session(second).start(says("now"))).await;
    assert!(matches!(refused, Err(MekaError::Leaving)), "{refused:?}");
    gate.cancel();
    let closing = next_end(&mut events).await;
    assert_eq!(closing.ending.status, TurnStatus::Succeeded);
}

/// Stopping for leaving begins leaving and asks the turn running in each root session resident here
/// to stop as the shutdown's, answering how many it asked: what each turn was opened on waits,
/// nothing opens after it, an idle session is left idle, and a turn asked for after it is refused
/// as leaving.
#[tokio::test(start_paused = true)]
async fn stopping_for_leaving_begins_leaving_and_leaves_what_each_turn_was_opened_on_waiting() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let gate = CancellationToken::new();
    let mut running = Vec::new();
    for _ in 0..2 {
        let id = stored(&install, &runtime).await;
        // Held before anything streams: the provider has not accepted what the turn read.
        let provider = scripts.give(id, vec![
            vec![MockEvent::Hold { gate: gate.clone() }],
            text_round("never"),
        ]);
        let handle = runtime.session(id);
        let events = within(handle.attach(Observer::default()))
            .await
            .expect("attached");
        let left = within(handle.enqueue(item("waiting work")))
            .await
            .expect("left")
            .item;
        within(provider.streams_reach(1)).await;
        running.push((handle, events, left, provider));
    }
    let idle = stored(&install, &runtime).await;
    scripts.give(idle, vec![text_round("later")]);
    let idle = runtime.session(idle);
    within(idle.status()).await.expect("open");

    let asked = within(runtime.stop_for_leaving()).await.expect("asked");
    assert_eq!(asked, 2);
    assert!(runtime.is_leaving());
    for (handle, events, left, provider) in &mut running {
        let closing = next_end(events).await;
        assert_eq!(
            (closing.ending.status, closing.ending.reason),
            (
                TurnStatus::Canceled,
                Some(meka_base::turn::CancelReason::ServerShutdown)
            )
        );
        // Served behind what the turn's end opens.
        let status = within(handle.status()).await.expect("serves");
        assert_eq!(status.state, crate::event::SessionState::Idle);
        assert_eq!(provider.streams().len(), 1, "nothing opened after it");
        let waiting = store
            .inbox_store()
            .get(left.id)
            .await
            .expect("read")
            .expect("the item");
        assert_eq!(waiting.state(), InboxState::Pending);
    }
    let refused = within(idle.start(says("now"))).await;
    assert!(matches!(refused, Err(MekaError::Leaving)), "{refused:?}");
}

/// A release mid-turn stops the turn as its holder going, not as anybody asking: what the turn was
/// opened on waits for whoever serves the session next, and the turn's row records `abandoned`, or
/// `server_shutdown` once the process has begun leaving.
#[tokio::test(start_paused = true)]
async fn a_release_mid_turn_leaves_what_the_turn_was_opened_on_waiting() {
    for (leaving, reason) in [
        (false, meka_base::turn::CancelReason::Abandoned),
        (true, meka_base::turn::CancelReason::ServerShutdown),
    ] {
        let install = Install::new();
        let scripts = Scripts::new();
        let runtime = install.runtime(&scripts).await;
        let store = runtime.store_for_test();
        let id = stored(&install, &runtime).await;
        let gate = CancellationToken::new();
        // Held before anything streams: the provider has not accepted what the turn read.
        let provider = scripts.give(id, vec![
            vec![MockEvent::Hold { gate: gate.clone() }],
            text_round("never"),
        ]);
        let handle = runtime.session(id);
        let mut events = within(handle.attach(Observer::default()))
            .await
            .expect("attached");
        let left = within(handle.enqueue(item("waiting work")))
            .await
            .expect("left")
            .item;
        within(provider.streams_reach(1)).await;
        if leaving {
            runtime.begin_leaving();
        }
        let released = handle.release(Undelivered::Stay);
        let closing = next_end(&mut events).await;
        within(released).await.expect("released");
        let (turns, _) = store
            .turn_store()
            .list_turns(id, 10, None)
            .await
            .expect("its turns");
        let recorded: Vec<_> = turns.iter().map(|turn| (turn.id, turn.reason)).collect();
        assert_eq!(
            recorded,
            [(closing.turn_id, Some(reason))],
            "leaving: {leaving}"
        );
        let waiting = store
            .inbox_store()
            .get(left.id)
            .await
            .expect("read")
            .expect("the item");
        assert_eq!(waiting.state(), InboxState::Pending, "leaving: {leaving}");
        assert_eq!(provider.streams().len(), 1, "leaving: {leaving}");
    }
}

/// A session whose row another process moved onto a profile the configuration lacks: a start at
/// the cap is refused for the cap, the slot asked for first; once a slot is free, for its profile,
/// before any turn is announced, and the slot is given back.
#[tokio::test(start_paused = true)]
async fn a_start_on_a_profile_the_configuration_lost_is_refused_and_gives_the_slot_back() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install
        .runtime_with(&scripts, RuntimeSettings {
            max_concurrent_turns: Some(1),
            ..settings()
        })
        .await;
    let store = runtime.store_for_test();
    let first = stored(&install, &runtime).await;
    let lost = stored(&install, &runtime).await;
    let gate = CancellationToken::new();
    let holder = scripts.give(first, vec![holding(&gate), text_round("again")]);
    let running = runtime.session(first);
    let mut events = within(running.attach(Observer::default()))
        .await
        .expect("attached");
    within(running.start(says("hold"))).await.expect("admitted");
    within(holder.streams_reach(1)).await;
    let refusing = runtime.session(lost);
    let mut watching = within(refusing.attach(Observer::default()))
        .await
        .expect("attached");
    within(watching.next()).await.expect("the snapshot");
    lose_its_profile(&store, lost).await;

    let at_cap = within(refusing.start(says("one"))).await;
    assert!(
        matches!(at_cap, Err(MekaError::TooManyTurns { .. })),
        "{at_cap:?}"
    );
    gate.cancel();
    next_end(&mut events).await;
    let refused = within(refusing.start(says("two"))).await;
    assert!(
        matches!(&refused, Err(MekaError::ProfileNotServed { name }) if name == "gone"),
        "{refused:?}"
    );
    within(refusing.status()).await.expect("serves");
    assert!(told(&mut watching).is_empty(), "nothing was announced");
    within(running.start(says("again")))
        .await
        .expect("the slot was given back");
}

/// A profile renamed from a shell, its rows moved and the file written by the door `meka profile
/// rename` runs, refuses the next turn of a session resident here as moved to a profile this
/// process has not read, whose remedy is to read the file again; once the process has read it,
/// the turn runs, on the new name.
#[tokio::test(start_paused = true)]
async fn a_rename_made_from_a_shell_is_taken_by_a_resident_session_once_the_file_is_read_again() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let id = stored(&install, &runtime).await;
    scripts.give(id, vec![text_round("before"), text_round("after")]);
    let handle = runtime.session(id);
    let mut events = within(handle.attach(Observer::default()))
        .await
        .expect("attached");
    within(handle.start(says("before")))
        .await
        .expect("admitted");
    next_end(&mut events).await;
    let config = install
        .config_file()
        .parent()
        .expect("the config directory")
        .to_path_buf();
    let data = config
        .parent()
        .expect("the installation's root")
        .join("data");
    let shell = Directories::new(Some(config), Some(data));
    within(crate::installation::profile::rename_profile(
        "test-profile",
        "renamed",
        &runtime.store_for_test(),
        &shell,
    ))
    .await
    .expect("renamed from a shell");

    let refused = within(handle.start(says("after"))).await;
    assert!(
        matches!(&refused, Err(MekaError::ProfileNotServed { name }) if name == "renamed"),
        "{refused:?}"
    );
    within(runtime.apply(crate::apply::InstallationEdit::Reload))
        .await
        .expect("read again");
    within(handle.start(says("after")))
        .await
        .expect("admitted once the file is read again");
    next_end(&mut events).await;
    let (_, live) = runtime.lookup(id).expect("resident");
    assert_eq!(
        live.settings.map(|settings| settings.profile).as_deref(),
        Some("renamed")
    );
}

/// A profile renamed from a shell and read again here is the name a session resident here holds,
/// shows and tells from then on, ahead of any turn: its row is the carrier, and the name it held
/// is one the configuration no longer has.
#[tokio::test(start_paused = true)]
async fn a_rename_made_from_a_shell_is_what_a_resident_session_shows_once_the_file_is_read_again() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let id = stored(&install, &runtime).await;
    let handle = runtime.session(id);
    let mut events = within(handle.attach(Observer::default()))
        .await
        .expect("attached");
    let config = install
        .config_file()
        .parent()
        .expect("the config directory")
        .to_path_buf();
    let data = config
        .parent()
        .expect("the installation's root")
        .join("data");
    let shell = Directories::new(Some(config), Some(data));
    within(crate::installation::profile::rename_profile(
        "test-profile",
        "renamed",
        &runtime.store_for_test(),
        &shell,
    ))
    .await
    .expect("renamed from a shell");
    within(handle.status()).await.expect("serves");
    let before: Vec<Arc<Event>> = told(&mut events);
    assert!(
        !before
            .iter()
            .any(|event| matches!(&**event, Event::Session(record) if record.settings.profile == "renamed")),
        "nothing here is told of the rename before the file is read again: {before:?}"
    );

    within(runtime.apply(crate::apply::InstallationEdit::Reload))
        .await
        .expect("read again");
    // Behind the refit the reload sent.
    let status = within(handle.status()).await.expect("serves");
    assert_eq!(status.record.settings.profile, "renamed");
    assert!(
        status.record.profile.reads_images.is_some(),
        "the profile it names is one the configuration has"
    );
    let (_, live) = runtime.lookup(id).expect("resident");
    assert_eq!(
        live.settings.map(|settings| settings.profile).as_deref(),
        Some("renamed")
    );
    let records: Vec<String> = told(&mut events)
        .iter()
        .filter_map(|event| match &**event {
            Event::Session(record) => Some(record.settings.profile.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(records, ["renamed"], "its record is told once, renamed");
}

/// Move resident session `id`'s row onto a profile the configuration has not, as another process
/// may.
pub(crate) async fn lose_its_profile(store: &Store, id: Uuid) {
    store
        .update_session(id, SessionPatch {
            profile: Some("gone".to_string()),
            ..SessionPatch::default()
        })
        .await
        .expect("moved");
}

/// A session whose row names a project the store no longer has refuses a start for it.
#[tokio::test(start_paused = true)]
async fn a_start_on_a_project_the_store_lost_is_refused() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let id = stored(&install, &runtime).await;
    let handle = runtime.session(id);
    within(handle.status()).await.expect("opens");
    store
        .run_sql_for_test(&format!(
            "UPDATE sessions SET project = 'gone' WHERE id = '{id}'"
        ))
        .await;
    let refused = within(handle.start(says("one"))).await;
    assert!(
        matches!(&refused, Err(MekaError::UnknownProject { .. })),
        "{refused:?}"
    );
}

/// An opening refused after it read the conversation leaves the session's rows as they were: the
/// repair of a call a crash left unanswered, which the read makes, is written only once nothing
/// can refuse the opening, and an opening that succeeds writes it.
#[tokio::test(start_paused = true)]
async fn an_opening_writes_the_repair_its_read_made_only_once_nothing_can_refuse_it() {
    use meka_base::conversation::{ContentBlock, Event as LogEvent, Message};
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let id = stored(&install, &runtime).await;
    let unanswered = Message {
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
    for message in [Message::user("run it"), unanswered] {
        store
            .save_event_marking_inbox(id, &LogEvent::Append(message), &[], None)
            .await
            .expect("seeded");
    }
    let profile = store
        .session_info(id)
        .await
        .expect("read")
        .expect("a row")
        .profile;
    // Its profile is refused at the repin, which follows the read.
    lose_its_profile(&store, id).await;
    let rows = store.load_events(id).await.expect("rows").len();

    let refused = within(runtime.session(id).status()).await;
    assert!(
        matches!(&refused, Err(MekaError::ProfileNotConfigured { .. })),
        "{refused:?}"
    );
    assert_eq!(
        store.load_events(id).await.expect("rows").len(),
        rows,
        "a refused opening wrote a row"
    );

    store
        .update_session(id, SessionPatch {
            profile: Some(profile),
            ..SessionPatch::default()
        })
        .await
        .expect("moved back");
    within(runtime.session(id).status()).await.expect("opens");
    assert_eq!(store.load_events(id).await.expect("rows").len(), rows + 1);
    assert!(
        store
            .load_conversation(id)
            .await
            .expect("read")
            .repair
            .is_none(),
        "the opening wrote its repair"
    );
}

/// A session's own turn refused for its profile puts the items it was offered off by the longest
/// wait, counting the attempt, each change told.
#[tokio::test(start_paused = true)]
async fn a_wake_s_turn_refused_for_its_profile_puts_its_items_off_by_the_longest_wait() {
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
    let mut watching = within(handle.attach(Observer::default()))
        .await
        .expect("attached");
    within(watching.next()).await.expect("the snapshot");
    lose_its_profile(&store, id).await;

    let left = within(handle.enqueue(item("waiting work")))
        .await
        .expect("left")
        .item;
    within(handle.status()).await.expect("serves");
    let after = store
        .inbox_store()
        .get(left.id)
        .await
        .expect("read")
        .expect("the item");
    assert_eq!(after.attempts, 1);
    assert_eq!(
        after.not_before,
        Some(store.clock().now() + chrono::Duration::minutes(5))
    );
    assert!(
        told(&mut watching).iter().any(|event| matches!(&**event,
            Event::Inbox(change) if change.item.id == left.id
                && change.was == Some(InboxState::Pending)
                && change.item.attempts == 1)),
        "the change is told"
    );
}

/// A wake's turn refused for what it runs on puts its item off recording the refusal as the process
/// states it, and gives it up once the next attempt would land past the ceiling, told as given up
/// and recording that attempt's refusal, not the one before.
#[tokio::test(start_paused = true)]
async fn a_refused_wake_puts_off_then_gives_up_recording_each_refusal_as_the_process_states_it() {
    let install = Install::new();
    let scripts = Scripts::new();
    let stated = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let runtime = install
        .open_stating(
            &scripts,
            Serves::Held,
            RuntimeSettings {
                inbox_retry_ceiling: Duration::from_secs(7 * 60),
                ..settings()
            },
            Arc::new({
                let stated = Arc::clone(&stated);
                move |error: &MekaError| {
                    let count = stated.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                    format!("stated {count}: {error}")
                }
            }),
        )
        .await
        .runtime;
    let store = runtime.store_for_test();
    let id = stored(&install, &runtime).await;
    let handle = runtime.session(id);
    let mut watching = within(handle.attach(Observer::default()))
        .await
        .expect("attached");
    within(watching.next()).await.expect("the snapshot");
    lose_its_profile(&store, id).await;
    let left = within(handle.enqueue(item("waiting work")))
        .await
        .expect("left")
        .item;
    within(handle.status()).await.expect("serves");
    let read = || async {
        store
            .inbox_store()
            .get(left.id)
            .await
            .expect("read")
            .expect("the item")
    };
    let put_off = read().await;
    assert_eq!(
        (put_off.state(), put_off.attempts),
        (InboxState::Pending, 1)
    );
    assert!(
        put_off
            .last_error
            .as_deref()
            .is_some_and(|error| error.starts_with("stated 1: ")),
        "{put_off:?}"
    );

    tokio::time::advance(Duration::from_secs(5 * 60)).await;
    handle.wake();
    within(handle.status()).await.expect("serves");
    let given_up = read().await;
    assert_eq!(given_up.state(), InboxState::Withdrawn);
    assert!(
        given_up
            .last_error
            .as_deref()
            .is_some_and(|error| error.starts_with("stated 2: ")),
        "{given_up:?}"
    );
    assert!(
        told(&mut watching).iter().any(|event| matches!(&**event,
            Event::Inbox(change) if change.item.id == left.id
                && change.withdrawal == Some(crate::event::Withdrawal::GivenUp))),
        "told as given up"
    );
}

/// How the process was set up to word an error in a given-up item's reason reaches a session it
/// opens from its row: the item a failed turn gives up on keeps its reason worded so.
#[tokio::test(start_paused = true)]
async fn a_session_the_process_opens_words_a_given_up_item_s_reason_as_the_process_does() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install
        .runtime_wording(
            &scripts,
            Arc::new(|error: &MekaError| format!("worded: {}", error.to_string().len())),
        )
        .await;
    let store = runtime.store_for_test();
    let id = stored(&install, &runtime).await;
    scripts.give(id, vec![vec![MockEvent::Fail {
        message: "no".to_string(),
    }]]);
    let handle = runtime.session(id);
    let mut watching = within(handle.attach(Observer::default()))
        .await
        .expect("attached");
    let left = within(handle.enqueue(item("waiting work")))
        .await
        .expect("left")
        .item;
    next_end(&mut watching).await;
    let given_up = store
        .inbox_store()
        .get(left.id)
        .await
        .expect("read")
        .expect("the item");
    assert_eq!(given_up.state(), InboxState::Withdrawn);
    assert!(
        given_up
            .failure
            .as_deref()
            .is_some_and(|reason| reason.contains(": worded: ")),
        "{given_up:?}"
    );
}

/// ... and gives them up when the next attempt would land past the retry ceiling.
#[tokio::test(start_paused = true)]
async fn a_wake_s_turn_refused_for_its_profile_gives_up_on_items_past_the_ceiling() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let id = stored(&install, &runtime).await;
    let handle = runtime.session(id);
    within(handle.status()).await.expect("opens");
    lose_its_profile(&store, id).await;
    let left = within(handle.enqueue(item("waiting work")))
        .await
        .expect("left")
        .item;
    within(handle.status()).await.expect("serves");
    let after = store
        .inbox_store()
        .get(left.id)
        .await
        .expect("read")
        .expect("the item");
    assert_eq!(after.state(), InboxState::Withdrawn, "{after:?}");
}

/// The configuration as it is now reaches a resident session at its next turn: a profile edited
/// to read no images refuses the next prompt with one.
#[tokio::test(start_paused = true)]
async fn an_edited_profile_reaches_a_resident_session_at_its_next_turn() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let id = stored(&install, &runtime).await;
    scripts.give(id, vec![text_round("seen")]);
    let handle = runtime.session(id);
    let mut events = within(handle.attach(Observer::default()))
        .await
        .expect("attached");
    within(handle.start(showing("look")))
        .await
        .expect("the profile reads images");
    next_end(&mut events).await;

    install.serve(
        &runtime,
        &CONFIG.replace(
            "model = \"test-model\"\n",
            "model = \"test-model\"\nvision = false\n",
        ),
    );
    let refused = within(handle.start(showing("again"))).await;
    assert!(
        matches!(&refused, Err(MekaError::Config(message)) if message.contains("does not read images")),
        "{refused:?}"
    );
}

/// A prompt's image on a profile that reads none, with no host's door ahead of the session, is
/// refused by the engine's admission in the refusal every door raises, naming the profile, so
/// each host words it with its own remedy; nothing is written for it.
#[tokio::test(start_paused = true)]
async fn a_prompt_s_image_the_profile_cannot_read_is_refused_by_the_engine_as_the_doors_refuse_it()
{
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    install.serve(
        &runtime,
        &CONFIG.replace(
            "model = \"test-model\"\n",
            "model = \"test-model\"\nvision = false\n",
        ),
    );
    let id = stored(&install, &runtime).await;
    scripts.give(id, vec![text_round("never asked")]);

    let refused = within(runtime.session(id).start(showing("look"))).await;
    assert!(
        matches!(&refused, Err(MekaError::ProfileReadsNoImages { profile }) if profile == "test-profile"),
        "{refused:?}"
    );
    let turns = within(runtime.catalog().turns(id, None, 10))
        .await
        .expect("its turns");
    assert!(turns.turns.is_empty(), "nothing written: {turns:?}");
}

/// The row is the carrier: a resident session whose row is moved onto another profile runs on it
/// at its next turn, and tells and shows it.
#[tokio::test(start_paused = true)]
async fn a_resident_session_follows_its_row_onto_another_profile_at_its_next_turn() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let id = stored(&install, &runtime).await;
    scripts.give(id, vec![text_round("moved")]);
    let handle = runtime.session(id);
    let mut events = within(handle.attach(Observer::default()))
        .await
        .expect("attached");
    store
        .update_session(id, SessionPatch {
            profile: Some("other-profile".to_string()),
            ..SessionPatch::default()
        })
        .await
        .expect("moved");
    within(handle.start(says("go"))).await.expect("admitted");
    // Told as it is made, ahead of the turn: a record told later, the title's, would say it too.
    let mut moved = false;
    loop {
        let published = within(events.next())
            .await
            .expect("the subscription goes on");
        match &*published.event {
            Event::Session(record) if record.settings.profile == "other-profile" => moved = true,
            Event::Turn(TurnEvent::Started(_)) => break,
            _ => {}
        }
    }
    assert!(moved, "the move is told");
    next_end(&mut events).await;
    let status = within(handle.status()).await.expect("serves");
    assert_eq!(status.record.settings.profile, "other-profile");
    assert_eq!(
        handle.live().settings.map(|settings| settings.profile),
        Some("other-profile".to_string())
    );
}

/// A prompt with an image.
pub(crate) fn showing(words: &str) -> NewTurn {
    NewTurn {
        input: TurnInput::words(words.to_string(), vec![
            meka_base::image::ImageSource::Base64 {
                media_type: "image/png".to_string(),
                data: "QUJD".to_string(),
            },
        ])
        .expect("words and an image"),
        ..says(words)
    }
}

/// Runtime settings that let a session go a minute after its last activity.
pub(crate) fn idle_after_a_minute() -> RuntimeSettings {
    RuntimeSettings {
        idle_release: Some(Duration::from_secs(60)),
        ..settings()
    }
}

/// A session is let go `idle_release` after its last activity, and not before; a read is no
/// activity, and a handle kept across it is answered as closed.
#[tokio::test(start_paused = true)]
async fn a_session_is_let_go_idle_release_after_its_last_activity_and_not_before() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime_with(&scripts, idle_after_a_minute()).await;
    let store = runtime.store_for_test();
    let handle = within(runtime.create(install.session()))
        .await
        .expect("created");
    let id = handle.id().expect("its row is written");
    wait(50).await;
    within(handle.status()).await.expect("a read");
    wait(9).await;
    assert!(registered(&runtime, id), "not before its time");
    wait(2).await;
    assert!(let_go(&runtime, &store, id).await, "let go on time");
    let closed = within(handle.status()).await;
    assert!(
        matches!(closed, Err(MekaError::SessionClosed)),
        "{closed:?}"
    );
}

/// A change served is activity: the idle time runs from it.
#[tokio::test(start_paused = true)]
async fn a_change_served_is_activity_for_the_idle_clock() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime_with(&scripts, idle_after_a_minute()).await;
    let store = runtime.store_for_test();
    let handle = within(runtime.create(install.session()))
        .await
        .expect("created");
    let id = handle.id().expect("its row is written");
    wait(30).await;
    within(handle.set(SettingChange::Title(Some("named".to_string()))))
        .await
        .expect("set");
    wait(31).await;
    assert!(registered(&runtime, id), "the change was activity");
    wait(30).await;
    assert!(let_go(&runtime, &store, id).await);
}

/// A session is not let go while a turn runs, and the idle time runs from the turn's end.
#[tokio::test(start_paused = true)]
async fn a_session_is_not_let_go_while_a_turn_runs_and_its_idle_time_runs_from_the_turn_s_end() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime_with(&scripts, idle_after_a_minute()).await;
    let store = runtime.store_for_test();
    let id = stored(&install, &runtime).await;
    let gate = CancellationToken::new();
    let provider = scripts.give(id, vec![holding(&gate)]);
    let handle = runtime.session(id);
    let mut events = within(handle.attach(Observer::default()))
        .await
        .expect("attached");
    within(handle.start(says("hold"))).await.expect("admitted");
    within(provider.streams_reach(1)).await;
    wait(90).await;
    assert!(registered(&runtime, id), "a turn runs");
    gate.cancel();
    next_end(&mut events).await;
    wait(59).await;
    assert!(registered(&runtime, id), "the turn's end was activity");
    wait(2).await;
    assert!(let_go(&runtime, &store, id).await);
}

/// A session is not let go while an observer that keeps it loaded is attached; once it detaches,
/// the session goes.
#[tokio::test(start_paused = true)]
async fn a_session_is_not_let_go_while_an_observer_keeps_it_loaded() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime_with(&scripts, idle_after_a_minute()).await;
    let store = runtime.store_for_test();
    let handle = within(runtime.create(install.session()))
        .await
        .expect("created");
    let id = handle.id().expect("its row is written");
    let keeping = within(handle.attach(Observer {
        keeps_loaded: true,
        ..Observer::default()
    }))
    .await
    .expect("attached");
    wait(90).await;
    assert!(registered(&runtime, id), "kept loaded");
    drop(keeping);
    wait(1).await;
    assert!(let_go(&runtime, &store, id).await);
}

/// A session the process hands out is not let go within `idle_release` of it: by `session` and by
/// `resident` alike, and the handle handed out serves.
#[tokio::test(start_paused = true)]
async fn a_session_handed_out_is_not_let_go_within_idle_release_of_it() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime_with(&scripts, idle_after_a_minute()).await;
    let store = runtime.store_for_test();
    for by_resident in [false, true] {
        let handle = within(runtime.create(install.session()))
            .await
            .expect("created");
        let id = handle.id().expect("its row is written");
        wait(50).await;
        let handed = if by_resident {
            runtime.resident(id).expect("resident")
        } else {
            runtime.session(id)
        };
        assert!(handed.is_same_session_as(&handle));
        wait(11).await;
        assert!(
            registered(&runtime, id),
            "handed out: by resident {by_resident}"
        );
        within(handed.status())
            .await
            .expect("the handle handed out serves");
        wait(50).await;
        assert!(
            let_go(&runtime, &store, id).await,
            "by resident {by_resident}"
        );
    }
}

/// What the process reads of a session for itself, and the wake it sends it, are no activity: a
/// session it watches, looks up and wakes is let go on time all the same.
#[tokio::test(start_paused = true)]
async fn what_the_runtime_reads_of_a_session_for_itself_is_not_activity() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime_with(&scripts, idle_after_a_minute()).await;
    let store = runtime.store_for_test();
    let handle = within(runtime.create(install.session()))
        .await
        .expect("created");
    let id = handle.id().expect("its row is written");
    wait(50).await;
    let _watching = within(runtime.observe(id, Observer::default()))
        .await
        .expect("watched");
    let (looked, _) = runtime.lookup(id).expect("resident");
    assert!(looked.is_same_session_as(&handle));
    // What a slot given back, and the watcher, send.
    handle.wake();
    wait(11).await;
    assert!(let_go(&runtime, &store, id).await);
}

/// A session let go for idleness is deleted when the process says so and nothing in its tree is
/// pinned or scheduled, and closed.
#[tokio::test(start_paused = true)]
async fn a_session_let_go_for_idleness_is_deleted_when_the_process_says_so() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install
        .runtime_with(&scripts, RuntimeSettings {
            delete_when_idle: true,
            ..idle_after_a_minute()
        })
        .await;
    let store = runtime.store_for_test();
    let handle = within(runtime.create(install.session()))
        .await
        .expect("created");
    let id = handle.id().expect("its row is written");
    let watching = within(handle.attach(Observer::default()))
        .await
        .expect("attached");
    wait(61).await;
    assert!(
        matches!(*last_event(watching).await, Event::Closed),
        "closed"
    );
    assert!(!store.session_exists(id).await.expect("reads"), "deleted");
}

/// A session let go for idleness while an item it accepted waits out its retry is not deleted:
/// the session and the item stay for the retry.
#[tokio::test(start_paused = true)]
async fn a_session_with_an_item_waiting_out_its_retry_is_not_deleted_for_idleness() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install
        .runtime_with(&scripts, RuntimeSettings {
            delete_when_idle: true,
            inbox_retry_ceiling: Duration::from_secs(60 * 60),
            ..idle_after_a_minute()
        })
        .await;
    let store = runtime.store_for_test();
    let handle = within(runtime.create(install.session()))
        .await
        .expect("created");
    let id = handle.id().expect("its row is written");
    // Its row names a profile the configuration lost, so the turn its item opens is refused at
    // admission and the item is put off, to be tried again within the ceiling.
    lose_its_profile(&store, id).await;
    let left = within(handle.enqueue(item("later")))
        .await
        .expect("left")
        .item;
    wait(1).await;
    let waiting = store
        .inbox_store()
        .get(left.id)
        .await
        .expect("reads")
        .expect("the item");
    assert_eq!(waiting.attempts, 1, "put off: {waiting:?}");
    assert_eq!(waiting.state(), meka_base::inbox::InboxState::Pending);

    wait(61).await;
    assert!(
        store.session_exists(id).await.expect("reads"),
        "deleted for idleness with an item still waiting out its retry"
    );
    assert!(
        store
            .inbox_store()
            .get(left.id)
            .await
            .expect("reads")
            .is_some()
    );
}

/// A pinned session let go for idleness stays, and is closed.
#[tokio::test(start_paused = true)]
async fn a_pinned_session_let_go_for_idleness_stays_and_is_closed() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install
        .runtime_with(&scripts, RuntimeSettings {
            delete_when_idle: true,
            ..idle_after_a_minute()
        })
        .await;
    let store = runtime.store_for_test();
    let handle = within(runtime.create(install.session()))
        .await
        .expect("created");
    let id = handle.id().expect("its row is written");
    within(handle.set(SettingChange::Pinned(true)))
        .await
        .expect("pinned");
    let watching = within(handle.attach(Observer::default()))
        .await
        .expect("attached");
    wait(61).await;
    assert!(
        matches!(*last_event(watching).await, Event::Closed),
        "closed"
    );
    assert!(store.session_exists(id).await.expect("reads"), "kept");
}

/// A session its holder lets go is not deleted, whatever the process does with idle ones.
#[tokio::test(start_paused = true)]
async fn a_session_its_holder_lets_go_is_not_deleted() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install
        .runtime_with(&scripts, RuntimeSettings {
            delete_when_idle: true,
            ..idle_after_a_minute()
        })
        .await;
    let store = runtime.store_for_test();
    let id = stored(&install, &runtime).await;
    assert!(store.session_exists(id).await.expect("reads"), "kept");
}

/// A shutdown stops a turn, waits for it up to the grace, gives up on it then and reports it
/// abandoned, its row saying the shutdown stopped it, closes the session, stops the hourly sweeper,
/// and leaves the store closed with every write before it landed.
#[tokio::test(start_paused = true)]
async fn shutdown_stops_a_turn_waits_up_to_the_grace_and_reports_what_it_abandoned() {
    let install = Install::with("\n[session]\nretention = \"1d\"\n");
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let id = stored(&install, &runtime).await;
    let provider = scripts.give(id, vec![stalled()]);
    let handle = runtime.session(id);
    let watching = within(handle.attach(Observer::default()))
        .await
        .expect("attached");
    let turn = within(handle.start(says("stall")))
        .await
        .expect("admitted")
        .turn_id;
    within(provider.streams_reach(1)).await;

    let kept = runtime.clone();
    let report = within(runtime.shutdown()).await;
    assert!(report.aborted.is_empty(), "{report:?}");
    let [released] = report.released.as_slice() else {
        panic!("one session released: {report:?}");
    };
    assert!(released.abandoned, "the turn outlived the grace");
    assert!(
        matches!(*last_event(watching).await, Event::Closed),
        "closed"
    );
    assert!(kept.is_leaving());
    let sweeper = kept
        .process
        .sweeper
        .as_ref()
        .expect("a host's process sweeps");
    within(async {
        while !sweeper.is_finished() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await;
    let refused = store.session_info(id).await;
    assert!(refused.is_err(), "the store is closed: {refused:?}");
    let again = install.store_again().await;
    let record = again
        .turn_store()
        .get_turn(id, turn)
        .await
        .expect("the turns read")
        .expect("the turn's row");
    assert!(record.ended_at.is_some(), "the turn's ending landed");
    assert_eq!(
        (record.status, record.reason),
        (
            Some(TurnStatus::Canceled),
            Some(meka_base::turn::CancelReason::ServerShutdown)
        ),
        "the turn given up on is recorded as stopped by the shutdown: {record:?}"
    );
}

/// A turn a shutdown stops in time is not abandoned; the items it was opened on wait for whoever
/// serves the session next, and so do the outcomes not delivered.
#[tokio::test(start_paused = true)]
async fn a_turn_a_shutdown_stops_in_time_is_not_abandoned_and_what_it_had_waits() {
    let install = Install::with("\n[background]\nenabled = true\n");
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let id = stored(&install, &runtime).await;
    let gate = CancellationToken::new();
    // Nothing of the reply is produced, so the stopped turn takes its prompt back.
    let provider = scripts.give(id, vec![vec![MockEvent::Hold { gate: gate.clone() }]]);
    let handle = runtime.session(id);
    let left = within(handle.enqueue(item("waiting work")))
        .await
        .expect("left")
        .item;
    within(provider.streams_reach(1)).await;
    let outcome = finished_outcome(&store, id).await;

    let report = within(runtime.shutdown()).await;
    let [released] = report.released.as_slice() else {
        panic!("one session released: {report:?}");
    };
    assert!(!released.abandoned, "{report:?}");
    let again = install.store_again().await;
    let turns = again
        .turn_store()
        .load_turns_for_test(id)
        .await
        .expect("read");
    assert!(
        matches!(&turns[..], [turn] if turn.status == Some(TurnStatus::Canceled) && turn.reason == Some(meka_base::turn::CancelReason::ServerShutdown)),
        "the shutdown stopped the turn: {turns:?}"
    );
    let after = again
        .inbox_store()
        .get(left.id)
        .await
        .expect("read")
        .expect("the item");
    assert_eq!(after.state(), InboxState::Pending, "{after:?}");
    let task = again
        .background_store()
        .background_task_by_id(&outcome)
        .await
        .expect("read")
        .expect("the task");
    assert!(task.delivered_at.is_none(), "{task:?}");
    gate.cancel();
}

/// A finished background task of session `id` whose outcome no turn has read.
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

/// A shutdown releases every session, one whose row is not written yet included, and none opens
/// once it has: asked for or created, each is refused as leaving.
#[tokio::test(start_paused = true)]
async fn shutdown_releases_every_session_and_none_opens_after_it() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let id = stored(&install, &runtime).await;
    within(runtime.session(id).status()).await.expect("serves");
    let unwritten = within(runtime.create(NewSession {
        write_row: WriteRow::AtFirstTurn,
        ..install.session()
    }))
    .await
    .expect("created");
    assert!(unwritten.id().is_none());

    let kept = runtime.clone();
    let report = within(runtime.shutdown()).await;
    assert_eq!(report.released.len(), 2, "{report:?}");
    let refused = within(kept.session(id).status()).await;
    assert!(matches!(refused, Err(MekaError::Leaving)), "{refused:?}");
    let refused = refusal_of(within(kept.create(install.session())).await);
    assert!(matches!(refused, MekaError::Leaving), "{refused:?}");
}

/// A session that has not ended when the shutdown's wait runs out is aborted where it stands and
/// reported, its lock given up with it.
#[tokio::test(start_paused = true)]
async fn shutdown_aborts_a_session_that_has_not_ended_and_reports_it() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let handle = within(runtime.create(install.session()))
        .await
        .expect("created");
    let id = handle.id().expect("its row is written");
    let _stalled = handle.stall_for_test();

    // Kept, so what the shutdown does not abort, dropping the last runtime would not either.
    let kept = runtime.clone();
    let report = within(runtime.shutdown()).await;
    assert!(report.released.is_empty(), "{report:?}");
    assert_eq!(report.aborted, vec![Some(id)]);
    within(handle.closed()).await;
    assert!(store.lock_session(id).is_ok(), "its lock went with it");
    drop(kept);
}

/// `Live` shows a session opening, idle, busy, idle again, its settings after a change, and
/// leaving, read with no command sent.
#[tokio::test(start_paused = true)]
async fn live_shows_a_session_opening_idle_busy_and_its_settings_after_a_set() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let id = stored(&install, &runtime).await;
    let gate = CancellationToken::new();
    scripts.give(id, vec![holding(&gate)]);
    let handle = runtime.session(id);
    assert_eq!(handle.live(), Live::OPENING);
    let mut live = handle.watch_live();
    within(live.wait_for(|live| live.state == crate::event::SessionState::Idle))
        .await
        .expect("shown");
    let settings = handle.live().settings.expect("its settings");
    assert_eq!(settings.profile, "test-profile");
    within(handle.start(says("hold"))).await.expect("admitted");
    within(live.wait_for(|live| matches!(live.state, crate::event::SessionState::Busy(_))))
        .await
        .expect("shown");
    within(handle.set(SettingChange::Title(Some("A title".to_string()))))
        .await
        .expect("set");
    assert_eq!(
        handle.live().settings.and_then(|settings| settings.title),
        Some("A title".to_string())
    );
    gate.cancel();
    within(live.wait_for(|live| live.state == crate::event::SessionState::Idle))
        .await
        .expect("shown");
    let _released = handle.release(Undelivered::Stay);
    within(live.wait_for(|live| live.state == crate::event::SessionState::Closing))
        .await
        .expect("shown");
}

/// The lookup answers a resident session's handle and what it shows, and nothing for a session that
/// is leaving or not resident here.
#[tokio::test(start_paused = true)]
async fn a_lookup_answers_a_resident_session_and_nothing_for_one_leaving() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let id = stored(&install, &runtime).await;
    scripts.give(id, vec![stalled()]);
    let handle = runtime.session(id);
    within(handle.status()).await.expect("serves");
    let (looked, live) = runtime.lookup(id).expect("resident");
    assert!(looked.is_same_session_as(&handle));
    assert_eq!(live.state, crate::event::SessionState::Idle);
    assert!(runtime.lookup(Uuid::new_v4()).is_none());

    within(handle.start(says("stall"))).await.expect("admitted");
    let _released = handle.release(Undelivered::Stay);
    within(handle.status()).await.expect("leaving, it answers");
    assert!(
        runtime.lookup(id).is_none(),
        "a session leaving is not looked up"
    );
}

/// A task of the runtime holds it without keeping it alive, and is aborted when the last runtime
/// is dropped.
#[tokio::test(start_paused = true)]
async fn a_task_of_the_runtime_holds_it_weakly_and_is_aborted_with_it() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let (held, dropped) = oneshot::channel::<()>();
    let (hand, handed) = oneshot::channel();
    runtime.spawn_task(move |weak| async move {
        let _held = held;
        if hand.send(weak).is_err() {
            tracing::debug!("the test stopped waiting");
        }
        std::future::pending::<()>().await;
    });
    let weak = within(handed).await.expect("handed");
    assert!(weak.upgrade().is_some());
    drop(runtime);
    assert!(within(dropped).await.is_err(), "the task was aborted");
    assert!(weak.upgrade().is_none(), "the process is gone");
}

/// A stored session's settings hold the title a person set, not the one its first words give its
/// row.
#[tokio::test(start_paused = true)]
async fn a_stored_session_s_settings_hold_the_title_a_person_set_not_its_derived_one() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let id = stored(&install, &runtime).await;
    scripts.give(id, vec![text_round("hi")]);
    let handle = runtime.session(id);
    run_a_turn(&handle, "hello there").await;
    within(handle.release(Undelivered::Stay))
        .await
        .expect("released");

    let status = within(runtime.session(id).status()).await.expect("opens");
    assert!(
        status
            .record
            .row
            .as_ref()
            .is_some_and(|row| !row.title.is_empty()),
        "the row is labeled by its first words"
    );
    assert_eq!(status.record.settings.title, None);
}

/// A session's idle time runs from its opening, however long that took: a successor that waited
/// for the session before it to go stays an idle time once it has opened.
#[tokio::test(start_paused = true)]
async fn a_session_s_idle_time_runs_from_its_opening_however_long_that_took() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime_with(&scripts, idle_after_a_minute()).await;
    let store = runtime.store_for_test();
    let id = stored(&install, &runtime).await;
    // A reply that takes two minutes to stop, so the session is two minutes leaving.
    let provider = scripts.give(id, vec![vec![MockEvent::Stall { ms: 120_000 }]]);
    let leaving = runtime.session(id);
    within(leaving.start(says("stall")))
        .await
        .expect("admitted");
    within(provider.streams_reach(1)).await;
    let _released = leaving.release(Undelivered::Stay);
    within(leaving.status()).await.expect("leaving, it answers");
    let successor = runtime.session(id);
    assert!(!successor.is_same_session_as(&leaving));
    within(successor.status())
        .await
        .expect("the successor opens");
    wait(50).await;
    assert!(registered(&runtime, id), "an idle time from its opening");
    wait(11).await;
    assert!(let_go(&runtime, &store, id).await);
}

/// A session whose row is not written yet resolves the profile it holds at admission: one the
/// configuration lost since it was created refuses its first turn.
#[tokio::test(start_paused = true)]
async fn a_session_with_no_row_yet_resolves_the_profile_it_holds_at_admission() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let handle = within(runtime.create(NewSession {
        write_row: WriteRow::AtFirstTurn,
        ..install.session()
    }))
    .await
    .expect("created");
    install.serve(
        &runtime,
        &CONFIG
            .replace(
                "default_profile = \"test-profile\"",
                "default_profile = \"other-profile\"",
            )
            .replace(
                "[profiles.test-profile]\naccount = \"test\"\nmodel = \"test-model\"\n\n",
                "",
            ),
    );
    let refused = within(handle.start(says("first words"))).await;
    assert!(
        matches!(&refused, Err(MekaError::ProfileNotConfigured { name, .. }) if name == "test-profile"),
        "{refused:?}"
    );
    assert!(handle.id().is_none(), "no row was written");
}

/// A shutdown releases a session that is leaving and the successor waiting for it, each once; the
/// successor, its predecessor gone only at the end of the grace, does not open: its row stays as it
/// was, and what was sent to it is refused as leaving.
#[tokio::test(start_paused = true)]
async fn shutdown_releases_a_session_leaving_and_its_successor() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let id = stored(&install, &runtime).await;
    let provider = scripts.give(id, vec![stalled()]);
    let leaving = runtime.session(id);
    within(leaving.start(says("stall")))
        .await
        .expect("admitted");
    within(provider.streams_reach(1)).await;
    let _released = leaving.release(Undelivered::Stay);
    within(leaving.status()).await.expect("leaving, it answers");
    // Asked for with what would write to the row, were it to open.
    let successor = runtime.session_with(id, OpenOptions {
        level: Some(Permission::Workspace),
        ..OpenOptions::default()
    });
    assert!(!successor.is_same_session_as(&leaving));
    let asked = successor.status();

    let report = within(runtime.shutdown()).await;
    let refused = within(asked).await;
    assert!(
        matches!(refused, Err(MekaError::Leaving)),
        "the successor did not open: {refused:?}"
    );
    let again = install.store_again().await;
    assert_eq!(
        row(&again, id).await.permission,
        Some(Permission::Read),
        "the row is as it was"
    );
    assert!(report.aborted.is_empty(), "{report:?}");
    assert_eq!(report.released.len(), 2, "{report:?}");
    assert!(
        report.released.iter().any(|released| released.abandoned),
        "the one leaving gave up on its turn: {report:?}"
    );
}

/// A shutdown checkpoints the store's write-ahead log before it closes the store, so the process
/// that opens it next replays none: here with another connection held open on the file, which
/// keeps SQLite from checkpointing on its own as the last connection closes.
#[tokio::test(start_paused = true)]
async fn shutdown_checkpoints_the_write_ahead_log_before_it_closes_the_store() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let held_open = install.store_again().await;
    let id = stored(&install, &runtime).await;
    scripts.give(id, vec![text_round("written")]);
    run_a_turn(&runtime.session(id), "write something").await;
    let log = PathBuf::from(format!(
        "{}-wal",
        store_path(&install.directories)
            .expect("the store's path")
            .display()
    ));
    assert!(
        std::fs::metadata(&log).expect("the log").len() > 0,
        "the turn is in the log"
    );

    within(runtime.shutdown()).await;
    assert_eq!(
        std::fs::metadata(&log).expect("the log").len(),
        0,
        "the log is checkpointed and truncated"
    );
    drop(held_open);
}

/// A recorded level the configuration no longer enables is read silently as the configured one,
/// and warned about once, by the opening that runs the session at that stand-in: not by one that
/// runs it at a level it asks for.
#[tokio::test(start_paused = true)]
async fn a_recorded_level_no_longer_enabled_is_warned_about_by_the_opening_that_runs_at_its_stand_in()
 {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let id = stored(&install, &runtime).await;
    store
        .update_session(id, SessionPatch {
            permission: Some(Permission::Unrestricted),
            ..SessionPatch::default()
        })
        .await
        .expect("recorded");
    let warning = "records permission level 'unrestricted'";
    let logs = meka_base::streams::capture::capture_logs(tracing::Level::WARN);

    let read = settings_of(
        &session_row(&store, id).await.expect("the row"),
        &runtime.process.assembly.config,
    );
    assert_eq!(read.level, Permission::Read);
    assert!(!logs.logged().contains(warning), "{}", logs.logged());

    let handle = runtime.session(id);
    within(handle.status()).await.expect("opens");
    within(handle.release(Undelivered::Stay))
        .await
        .expect("released");
    assert_eq!(
        logs.logged().matches(warning).count(),
        1,
        "{}",
        logs.logged()
    );

    let handle = runtime.session_with(id, OpenOptions {
        level: Some(Permission::Read),
        ..OpenOptions::default()
    });
    within(handle.status()).await.expect("opens");
    assert_eq!(
        logs.logged().matches(warning).count(),
        1,
        "an opening at the level it asks for says nothing: {}",
        logs.logged()
    );
}

/// The items of a turn a shutdown gave up on wait for whoever serves the session next: left
/// pending, with no failure recorded on them, and nothing told of them as given up on.
#[tokio::test(start_paused = true)]
async fn the_items_of_a_turn_a_shutdown_gave_up_on_stay_waiting() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let id = stored(&install, &runtime).await;
    let provider = scripts.give(id, vec![vec![MockEvent::Stall { ms: 60_000 }]]);
    let handle = runtime.session(id);
    let watching = within(handle.attach(Observer::default()))
        .await
        .expect("attached");
    let left = within(handle.enqueue(item("waiting work")))
        .await
        .expect("left")
        .item;
    within(provider.streams_reach(1)).await;

    let report = within(runtime.shutdown()).await;
    assert!(
        report.released.iter().any(|released| released.abandoned),
        "the turn was given up on: {report:?}"
    );
    let again = install.store_again().await;
    let after = again
        .inbox_store()
        .get(left.id)
        .await
        .expect("read")
        .expect("the item");
    assert_eq!(after.state(), InboxState::Pending, "{after:?}");
    assert_eq!(after.failure, None, "{after:?}");
    let mut watching = watching;
    let mut given_up = Vec::new();
    while let Some(published) = within(watching.next()).await {
        if let Event::Inbox(change) = &*published.event
            && change.item.state() == InboxState::Withdrawn
        {
            given_up.push(change.item.id);
        }
    }
    assert!(given_up.is_empty(), "told as given up on: {given_up:?}");
}

/// Every state a watcher of `Live` is shown, recorded as it is shown.
fn shown_states(handle: &SessionHandle) -> Arc<Mutex<Vec<crate::event::SessionState>>> {
    let shown = Arc::new(Mutex::new(Vec::new()));
    let mut live = handle.watch_live();
    tokio::spawn({
        let shown = Arc::clone(&shown);
        async move {
            while live.changed().await.is_ok() {
                let state = live.borrow_and_update().state.clone();
                meka_base::sync::lock(&shown).push(state);
            }
        }
    });
    shown
}

/// `Live` never shows a turn the engine refuses, and shows one it admits no later than its start
/// is told.
#[tokio::test(start_paused = true)]
async fn live_never_shows_a_turn_the_engine_refuses_and_shows_one_it_admits_by_its_start() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let id = stored(&install, &runtime).await;
    scripts.give(id, vec![text_round("seen")]);
    let handle = runtime.session(id);
    let mut events = within(handle.attach(Observer::default()))
        .await
        .expect("attached");
    install.serve(
        &runtime,
        &CONFIG.replace(
            "model = \"test-model\"\n",
            "model = \"test-model\"\nvision = false\n",
        ),
    );
    let shown = shown_states(&handle);
    within(handle.start(showing("look")))
        .await
        .expect_err("the engine refuses an image");
    within(handle.status()).await.expect("serves");
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    assert!(
        !meka_base::sync::lock(&shown)
            .iter()
            .any(|state| matches!(state, crate::event::SessionState::Busy(_))),
        "a refused turn was shown: {:?}",
        meka_base::sync::lock(&shown)
    );

    within(handle.start(says("words alone")))
        .await
        .expect("admitted");
    loop {
        let published = within(events.next())
            .await
            .expect("the subscription goes on");
        if matches!(&*published.event, Event::Turn(TurnEvent::Started(_))) {
            assert!(
                matches!(handle.live().state, crate::event::SessionState::Busy(_)),
                "shown by its start: {:?}",
                handle.live()
            );
            break;
        }
    }
}

/// A session whose opening failed shows that it is going.
#[tokio::test(start_paused = true)]
async fn a_session_whose_opening_failed_shows_it_is_closing() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let id = stored(&install, &runtime).await;
    lose_its_profile(&store, id).await;
    let handle = runtime.session(id);
    within(handle.status())
        .await
        .expect_err("the opening fails");
    assert_eq!(handle.live().state, crate::event::SessionState::Closing);
}

/// A session with a command waiting in its mailbox is not let go for idleness, asked in the step
/// that marks it leaving; with none, it is.
#[tokio::test(start_paused = true)]
async fn a_session_with_a_command_waiting_is_not_let_go_for_idleness() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let handle = within(runtime.create(install.session()))
        .await
        .expect("created");
    let id = handle.id().expect("its row is written");
    let key = {
        let mut residents = runtime.process.registry.lock();
        residents.index_written();
        residents.by_id[&id].key
    };
    // The session's own place, asked as the session asks; not dropped, which would take it out.
    let residence = std::mem::ManuallyDrop::new(Residence {
        registry: Arc::clone(&runtime.process.registry),
        key,
    });
    assert_eq!(
        residence.leave_if_idle(Duration::ZERO, &|| false),
        Err(Stays::Asked)
    );
    assert!(runtime.lookup(id).is_some(), "not marked leaving");
    assert_eq!(residence.leave_if_idle(Duration::ZERO, &|| true), Ok(()));
    assert!(runtime.lookup(id).is_none(), "marked leaving");
}

/// Watched as its idle time passes, a session answers the watcher a subscription, or says it is
/// not loaded once it has been let go; never that it closed. Run many times: which of a command
/// and the idle time a session serves first, when both are ready, is the loop's to pick.
#[tokio::test(start_paused = true)]
async fn a_session_watched_as_its_idle_time_passes_is_never_answered_closed() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime_with(&scripts, idle_after_a_minute()).await;
    for _ in 0..32 {
        let handle = within(runtime.create(install.session()))
            .await
            .expect("created");
        let id = handle.id().expect("its row is written");
        // Busy past its idle time, so the time has passed when it next asks.
        let go_on = handle.stall_for_test();
        wait(61).await;
        let watched = runtime.observe(id, Observer::default());
        if go_on.send(()).is_err() {
            tracing::debug!("the session stopped waiting");
        }
        let answered = within(watched).await;
        assert!(
            !matches!(answered, Err(MekaError::SessionClosed)),
            "{answered:?}"
        );
        within(handle.release(Undelivered::Stay))
            .await
            .expect("released");
    }
}

/// A turn that ends on its own as the grace runs out is not reported abandoned, whichever of its
/// end and the give-up the session serves first. Run many times, for the same reason.
#[tokio::test(start_paused = true)]
async fn a_turn_that_ends_as_the_grace_runs_out_is_not_reported_abandoned() {
    for _ in 0..24 {
        let install = Install::new();
        let scripts = Scripts::new();
        let runtime = install.runtime(&scripts).await;
        let id = stored(&install, &runtime).await;
        // A reply that ignores the stop and ends after the grace.
        let provider = scripts.give(id, vec![vec![
            MockEvent::Stall { ms: 6_000 },
            MockEvent::Text {
                text: "late".to_string(),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::EndTurn,
            },
        ]]);
        let handle = runtime.session(id);
        within(handle.start(says("slow"))).await.expect("admitted");
        within(provider.streams_reach(1)).await;
        let shutting_down = tokio::spawn(runtime.shutdown());
        wait(1).await;
        // Busy while the grace runs out and the turn ends, so both are ready when it next asks.
        let go_on = handle.stall_for_test();
        wait(7).await;
        if go_on.send(()).is_err() {
            tracing::debug!("the session stopped waiting");
        }
        let report = within(shutting_down).await.expect("the shutdown ends");
        assert!(
            report.released.iter().all(|released| !released.abandoned),
            "{report:?}"
        );
    }
}

/// The session of a stored session's id asked for while a release that named no grace waits on a
/// turn that ignores its stop, as an editor that closes a session mid-turn and loads it again asks,
/// opens once the process's grace has passed: the turn is given up then, not waited for to its end.
#[tokio::test(start_paused = true)]
async fn a_session_asked_for_behind_a_release_opens_once_the_process_s_grace_has_passed() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let id = stored(&install, &runtime).await;
    let ignores_its_stop = Duration::from_secs(10 * 60);
    let provider = scripts.give(id, vec![ignoring_its_stop_for(ignores_its_stop)]);
    let handle = runtime.session(id);
    within(handle.start(says("slow"))).await.expect("admitted");
    within(provider.streams_reach(1)).await;

    let asked = tokio::time::Instant::now();
    let mut live = handle.watch_live();
    let released = handle.release(Undelivered::Stay);
    within(live.wait_for(|live| live.state == crate::event::SessionState::Closing))
        .await
        .expect("closing");
    let successor = runtime.session(id);
    assert!(!successor.is_same_session_as(&handle), "a successor");
    within(successor.status())
        .await
        .expect("the session after it opens");
    let waited = asked.elapsed();
    assert!(
        waited < ignores_its_stop,
        "the turn was waited for to its end: {waited:?}"
    );
    let released = within(released).await.expect("released");
    assert!(released.abandoned, "{released:?}");
}

/// An edit of a stored session sent while a release that named no grace waits on a turn that
/// ignores its stop is made once the process's grace has passed, as the session asked for after it
/// opens then.
#[tokio::test(start_paused = true)]
async fn an_edit_behind_a_release_is_made_once_the_process_s_grace_has_passed() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let id = stored(&install, &runtime).await;
    let ignores_its_stop = Duration::from_secs(10 * 60);
    let provider = scripts.give(id, vec![ignoring_its_stop_for(ignores_its_stop)]);
    let handle = runtime.session(id);
    within(handle.start(says("slow"))).await.expect("admitted");
    within(provider.streams_reach(1)).await;

    let asked = tokio::time::Instant::now();
    let mut live = handle.watch_live();
    let released = handle.release(Undelivered::Stay);
    within(live.wait_for(|live| live.state == crate::event::SessionState::Closing))
        .await
        .expect("closing");
    let exported = runtime.catalog().export(id);
    within(exported).await.expect("exported");
    let waited = asked.elapsed();
    assert!(
        waited < ignores_its_stop,
        "the turn was waited for to its end: {waited:?}"
    );
    within(released).await.expect("released");
    assert!(store.session_exists(id).await.expect("reads"));
}

/// A reply that ignores its stop for `ignores`, then ends.
fn ignoring_its_stop_for(ignores: Duration) -> Vec<MockEvent> {
    vec![
        MockEvent::Stall {
            ms: u64::try_from(ignores.as_millis()).expect("milliseconds"),
        },
        MockEvent::Text {
            text: "late".to_string(),
        },
        MockEvent::MessageEnd {
            stop_reason: MockStopReason::EndTurn,
        },
    ]
}

/// A session created as a shutdown begins does not open: its row is never written.
#[tokio::test(start_paused = true)]
async fn a_session_created_as_a_shutdown_begins_does_not_open() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let created = runtime.create(install.session());
    let report = within(runtime.shutdown()).await;
    let refused = refusal_of(within(created).await);
    assert!(matches!(refused, MekaError::Leaving), "{refused:?}");
    assert_eq!(report.released.len(), 1, "{report:?}");
    let again = install.store_again().await;
    assert_eq!(again.last_session_id(None).await.expect("reads"), None);
}

/// Whether a session given an idle time is still resident just past it, when `command` was sent
/// to it shortly before.
async fn holds_it_loaded(command: impl AsyncFnOnce(&Runtime, &SessionHandle, Uuid)) -> bool {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install
        .open_with(&scripts, Serves::Nothing, idle_after_a_minute())
        .await
        .runtime;
    let handle = within(runtime.create(install.session()))
        .await
        .expect("created");
    let id = handle.id().expect("its row is written");
    wait(50).await;
    command(&runtime, &handle, id).await;
    wait(11).await;
    registered(&runtime, id)
}

/// A command served is activity for a session's idle clock, but for a read: a stop, an answer, an
/// attach that does not keep it loaded, an enqueue, a withdrawal and a schedule's cancel hold it,
/// and a status, the tools and the attach the process makes for itself do not.
#[tokio::test(start_paused = true)]
async fn a_command_served_is_activity_but_for_a_read() {
    assert!(
        holds_it_loaded(async |_, handle, _| {
            within(handle.stop(None)).await.expect("nothing to stop");
        })
        .await,
        "a stop"
    );
    assert!(
        holds_it_loaded(async |_, handle, _| {
            within(handle.answer(
                crate::event::ObserverId::for_test(1),
                crate::event::PromptId(Uuid::new_v4()),
                crate::event::Answer::Approval(crate::event::ApprovalAnswer::Allow),
            ))
            .await
            .expect_err("no such prompt");
        })
        .await,
        "an answer"
    );
    assert!(
        holds_it_loaded(async |_, handle, _| {
            let attached = within(handle.attach(Observer::default()))
                .await
                .expect("attached");
            drop(attached);
        })
        .await,
        "an attach"
    );
    assert!(
        holds_it_loaded(async |_, handle, _| {
            within(handle.enqueue(item("left"))).await.expect("left");
        })
        .await,
        "an enqueue"
    );
    assert!(
        holds_it_loaded(async |_, handle, _| {
            within(handle.withdraw(Uuid::new_v4()))
                .await
                .expect_err("no such item");
        })
        .await,
        "a withdrawal"
    );
    assert!(
        holds_it_loaded(async |_, handle, _| {
            within(handle.cancel_schedule(Uuid::new_v4().to_string()))
                .await
                .expect_err("no such schedule");
        })
        .await,
        "a schedule's cancel"
    );
    assert!(
        !holds_it_loaded(async |_, handle, _| {
            within(handle.status()).await.expect("a read");
        })
        .await,
        "a status"
    );
    assert!(
        !holds_it_loaded(async |_, handle, _| {
            within(handle.tools()).await.expect("a read");
        })
        .await,
        "the tools"
    );
    assert!(
        !holds_it_loaded(async |runtime, _, id| {
            let watching = within(runtime.observe(id, Observer::default()))
                .await
                .expect("watched");
            drop(watching);
        })
        .await,
        "the process's own attach"
    );
}

/// A start on a session whose row is gone is refused as not found, not run on what it held.
#[tokio::test(start_paused = true)]
async fn a_start_on_a_session_whose_row_is_gone_is_refused_as_not_found() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let id = stored(&install, &runtime).await;
    let handle = runtime.session(id);
    within(handle.status()).await.expect("opens");
    store
        .run_sql_for_test(&format!("DELETE FROM sessions WHERE id = '{id}'"))
        .await;
    let refused = within(handle.start(says("one"))).await;
    assert!(
        matches!(refused, Err(MekaError::SessionNotFound(gone)) if gone == id),
        "{refused:?}"
    );
}

/// A wake refused as the process leaving puts nothing off: the item stays due, its attempts as they
/// were.
#[tokio::test(start_paused = true)]
async fn a_wake_refused_as_leaving_puts_nothing_off() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let id = stored(&install, &runtime).await;
    let handle = runtime.session(id);
    within(handle.status()).await.expect("opens");
    runtime.begin_leaving();
    let left = within(handle.enqueue(item("waiting work")))
        .await
        .expect("left")
        .item;
    within(handle.status()).await.expect("serves");
    let after = store
        .inbox_store()
        .get(left.id)
        .await
        .expect("read")
        .expect("the item");
    assert_eq!(after.state(), InboxState::Pending, "{after:?}");
    assert_eq!(after.attempts, 0, "{after:?}");
    assert_eq!(after.not_before, None, "{after:?}");
}

/// A session let go for idleness leaves the outcomes not delivered yet for its next turn: in a
/// process that opens no turn for them meanwhile.
#[tokio::test(start_paused = true)]
async fn an_idle_release_leaves_the_outcomes_undelivered() {
    let install = Install::with("\n[background]\nenabled = true\n");
    let scripts = Scripts::new();
    let runtime = install
        .open_with(&scripts, Serves::Nothing, idle_after_a_minute())
        .await
        .runtime;
    let store = runtime.store_for_test();
    let handle = within(runtime.create(install.session()))
        .await
        .expect("created");
    let id = handle.id().expect("its row is written");
    let outcome = finished_outcome(&store, id).await;
    wait(61).await;
    assert!(let_go(&runtime, &store, id).await);
    let task = store
        .background_store()
        .background_task_by_id(&outcome)
        .await
        .expect("read")
        .expect("the task");
    assert!(task.delivered_at.is_none(), "{task:?}");
}

/// A session that could not be opened is removed through the guarded door. Its lock has gone by
/// then, and a process that resumes the newest session may have taken the row in between: held by
/// another, the row stays; held by nobody, it goes.
#[tokio::test]
async fn a_session_that_could_not_be_opened_is_left_to_whoever_took_it() {
    let store = Store::for_test().await;
    let taken = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create");
    let held = store.lock_session(taken).expect("another holder takes it");
    discard(&store, taken).await;
    assert!(
        store.session_exists(taken).await.expect("reads"),
        "the row stays with whoever holds it"
    );
    drop(held);

    let free = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create");
    discard(&store, free).await;
    assert!(
        !store.session_exists(free).await.expect("reads"),
        "a row nobody holds goes"
    );
}

// A process for a command.

/// What a process for a command is opened over: a config `validate()` refuses (its default
/// profile's account is not configured), an MCP server, a retention window, a stale `[tools]`
/// entry, and a `claude-subscription` account that states no device id.
const COMMAND_CONFIG: &str = "default_profile = \"orphaned\"\n\n[accounts.sub]\nbackend = \
                              \"claude-subscription\"\n\n[profiles.orphaned]\naccount = \
                              \"gone\"\nmodel = \"m\"\n\n[profiles.sub]\naccount = \"sub\"\nmodel \
                              = \"m\"\n\n[tools]\ndisabled_tools = [\"no_such_tool\"]\n\n\
                              [session]\nretention = \"1d\"\n\n[[mcp.servers]]\nname = \
                              \"absent\"\ntransport = \"stdio\"\ncommand = \
                              \"/nonexistent/meka-test-server\"\n";

/// A process for a command validates nothing, builds no MCP client, spawns no sweeper, starts
/// no watcher and no task of its own, walks no skill root, resolves no device id and warns of
/// nothing, while it lists and renames a project with a session on it; and its shutdown leaves the
/// store it was handed open.
#[tokio::test(start_paused = true)]
async fn a_process_for_a_command_starts_reads_and_writes_nothing_a_host_s_process_does() {
    let install = Install::configured(COMMAND_CONFIG);
    let skills = install.directories.skills_dir().expect("a skills root");
    std::fs::create_dir_all(skills.join("broken")).expect("a skill directory");
    std::fs::write(skills.join("broken").join("SKILL.md"), "not a skill at all").expect("SKILL.md");
    let store = install.store_again().await;
    store.add_project("alpha").await.expect("a project");
    let id = store
        .create_session(None, "sub".to_string())
        .await
        .expect("a session");
    store
        .update_session(id, SessionPatch {
            project: Some("alpha".to_string()),
            ..SessionPatch::default()
        })
        .await
        .expect("on the project");
    let before = std::fs::read(install.config_file()).expect("config.toml");
    let config = ResolvedConfig::resolve(
        CliOverrides::default(),
        &Environment::default(),
        &install.directories,
    );
    assert!(config.validate().is_err(), "no host starts on this file");
    assert!(config.retention.is_some() && !config.mcp_servers.is_empty());

    let logs = meka_base::streams::capture::capture_logs(tracing::Level::INFO);
    let runtime = Runtime::for_commands(config, store.clone());
    assert!(runtime.assembly().mcp_manager.is_none(), "an MCP client");
    assert!(runtime.process.sweeper.is_none(), "a sweeper");
    assert!(runtime.process.watcher.get().is_none(), "a watcher");
    assert!(
        meka_base::sync::lock(&runtime.process.tasks).is_empty(),
        "a task of the runtime's own"
    );
    let listed = within(runtime.installation().projects())
        .await
        .expect("the projects");
    assert_eq!(listed.len(), 1);
    assert_eq!((listed[0].name.as_str(), listed[0].sessions), ("alpha", 1));
    within(
        runtime.apply(crate::apply::InstallationEdit::RenameProject {
            name: "alpha".to_string(),
            to: "beta".to_string(),
        }),
    )
    .await
    .expect("renamed");
    let listed = within(runtime.installation().projects())
        .await
        .expect("the projects");
    assert_eq!((listed[0].name.as_str(), listed[0].sessions), ("beta", 1));
    within(runtime.shutdown()).await;

    assert_eq!(
        std::fs::read(install.config_file()).expect("config.toml"),
        before,
        "config.toml is as it was"
    );
    let logged = logs.logged();
    assert!(!logged.contains(" WARN "), "nothing is warned of: {logged}");
    within(store.list_projects())
        .await
        .expect("the store it was handed still answers");
}

/// A process for a command refuses every door that would make a session resident, at once and
/// with nothing taken or written, and a compaction is not asked again; the catalog's edit of a
/// dormant row, the resolution of an id, the project edits and the recall are served.
#[tokio::test(start_paused = true)]
async fn a_process_for_a_command_refuses_every_session_and_serves_the_rest() {
    let install = Install::new();
    let store = install.store_again().await;
    let id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("a session");
    let before = store.session_info(id).await.expect("read").expect("a row");
    let config = ResolvedConfig::resolve(
        CliOverrides::default(),
        &Environment::default(),
        &install.directories,
    );
    let runtime = Runtime::for_commands(config, store.clone());
    let refused = |error: &MekaError| matches!(error, MekaError::OpensNoSession);

    let created = within(runtime.create(install.session())).await;
    assert!(created.as_ref().is_err_and(refused), "create");
    let status = within(runtime.session(id).status()).await;
    assert!(status.as_ref().is_err_and(refused), "session: {status:?}");
    let with = within(
        runtime
            .session_with(id, OpenOptions {
                level: Some(Permission::Read),
                ..OpenOptions::default()
            })
            .status(),
    )
    .await;
    assert!(with.as_ref().is_err_and(refused), "session_with: {with:?}");
    match runtime.open_child(id, None) {
        Err(error) => assert!(refused(&error), "open_child: {error:?}"),
        Ok(_) => panic!("open_child: a child's place was handed out"),
    }
    let compacted = within(
        runtime
            .catalog()
            .compact(id, crate::edits::Compact::default()),
    )
    .await;
    assert!(
        compacted.as_ref().is_err_and(refused),
        "compact: {:?}",
        compacted.err()
    );
    assert_eq!(runtime.registered_for_test(), 0, "nothing is registered");
    assert!(store.lock_session(id).is_ok(), "and no lock is held");
    let after = store.session_info(id).await.expect("read").expect("a row");
    assert_eq!(after.updated_at, before.updated_at, "nothing is written");
    assert_eq!(
        store.all_session_ids().await.expect("the ids").len(),
        1,
        "nothing is created"
    );

    let record = within(
        runtime
            .catalog()
            .set(id, SettingChange::Title(Some("named".to_string()))),
    )
    .await
    .expect("a dormant row is edited");
    assert_eq!(record.settings.title.as_deref(), Some("named"));
    let resolved = within(runtime.resolve(&id.to_string()[..8]))
        .await
        .expect("resolved");
    assert_eq!(resolved, id);
    for edit in [
        crate::apply::InstallationEdit::AddProject {
            name: "alpha".to_string(),
        },
        crate::apply::InstallationEdit::RemoveProject {
            name: "alpha".to_string(),
        },
    ] {
        within(runtime.apply(edit)).await.expect("a project edit");
    }
    runtime
        .recall()
        .expect("the recall")
        .append("a line")
        .expect("kept");
    within(runtime.shutdown()).await;
}
