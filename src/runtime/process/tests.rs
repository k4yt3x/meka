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
    paths::Directories,
    task::TaskStatus,
    turn::TurnStatus,
};
use meka_provider::mock::{MockEvent, MockProvider, MockStopReason, text_round};
use tokio_util::sync::CancellationToken;

use super::*;
use crate::runtime::{
    event::{Event, TurnEvent},
    handle::{NewTurn, SettingChange, TurnInput, TurnOrigin, Undelivered},
};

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

/// An installation in a temporary directory: one configured profile, a store file, and a working
/// directory for the sessions it opens.
struct Install {
    root: tempfile::TempDir,
    directories: Directories,
}

/// The installation's `config.toml`: two profiles on one account, and two levels enabled.
const CONFIG: &str = "default_profile = \"test-profile\"\n\n[accounts.test]\nbackend = \
                      \"openai-chat-completions\"\nbase_url = \"http://127.0.0.1:9/\"\n\n\
                      [profiles.test-profile]\naccount = \"test\"\nmodel = \"test-model\"\n\n\
                      [profiles.other-profile]\naccount = \"test\"\nmodel = \"other-model\"\n\n\
                      [permissions]\ndefault = \"read\"\nenabled = [\"read\", \"workspace\"]\n";

impl Install {
    fn new() -> Self {
        Self::with("")
    }

    /// An installation whose `config.toml` adds `more` to [`CONFIG`].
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
        }
    }

    /// A runtime over this installation's store, whose sessions run on `scripts`.
    async fn runtime(&self, scripts: &Arc<Scripts>) -> Runtime {
        self.open(scripts, Serves::Held).await.runtime
    }

    /// A runtime that serves `serves`, as it opens.
    async fn open(&self, scripts: &Arc<Scripts>, serves: Serves) -> Opened {
        let config = ResolvedConfig::resolve(
            CliOverrides::default(),
            &Environment::default(),
            &self.directories,
        );
        Runtime::open(RuntimeSetup {
            config,
            clock: Clock::following_tokio_for_test(start_of_the_tests()),
            serves,
            settings: RuntimeSettings {
                idle_release: None,
                delete_when_idle: false,
                max_concurrent_turns: None,
                inbox_retry_ceiling: Duration::from_secs(60),
                reattach_grace: Duration::from_secs(30),
                shutdown_grace: Duration::from_secs(5),
                replay_events: 256,
            },
            providers: Some(scripts.factory()),
        })
        .await
        .expect("the runtime opens")
    }

    fn work(&self) -> PathBuf {
        self.root.path().join("work")
    }

    /// Serve `config` as the installation's file now, in `runtime`'s catalog.
    fn serve(&self, runtime: &Runtime, config: &str) {
        std::fs::write(
            self.directories.config_file().expect("a config file"),
            config,
        )
        .expect("config.toml");
        let file = meka_base::config::load_config_file_or_err(&self.directories).expect("parses");
        runtime.process.assembly.providers.replace_catalog(&file);
    }

    fn session(&self) -> NewSession {
        NewSession {
            level: Permission::Read,
            approvals: false,
            profile: None,
            project: None,
            directory: self.root.path().join("work"),
            roots: Vec::new(),
            readable_roots: Vec::new(),
            answers: ClientAnswers::default(),
            write_row: WriteRow::Now,
        }
    }
}

/// One scripted provider a session, by the session's id: the one the factory hands a session it
/// opens, and which sessions it was asked for.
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

    /// The script a session with no row yet runs on.
    fn give_unwritten(&self, rounds: Vec<Vec<MockEvent>>) -> Arc<MockProvider> {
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
            let provider: Arc<dyn meka_provider::Provider> =
                meka_base::sync::lock(&scripts.by_session)
                    .entry(session)
                    .or_insert_with(|| Arc::new(MockProvider::from_rounds(Vec::new())))
                    .clone();
            provider
        })
    }
}

fn says(words: &str) -> NewTurn {
    NewTurn {
        input: TurnInput::words(words.to_string(), Vec::new()).expect("words"),
        origin: TurnOrigin::Person,
        if_unanswered: PromptRetention::Keep,
        held: false,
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

/// Run one turn on `handle` and wait for its end.
async fn run_a_turn(handle: &SessionHandle, words: &str) {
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
async fn lock_is_free(store: &Store, id: Uuid) -> bool {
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
async fn row(store: &Store, id: Uuid) -> SessionSummary {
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
        .stored(id, options, None, handed)
        .await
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
    let conversation = store.load_conversation(id).await.expect("the conversation");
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
    assert_eq!(released.stopped, None, "nothing was stopped");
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
        let conversation = store.load_conversation(id).await.expect("the conversation");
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

/// The answers a session is created with are stored in `capabilities_json` exactly as `meka serve`
/// stores its capabilities, field for field and default for default, and read back both ways: what
/// HTTP writes is what the runtime reads, and what the runtime writes is what HTTP reads.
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
/// the session created with it, and its row holds what such a row holds today: no capabilities.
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

    assert_eq!(directory(&runtime).await, install.work());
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
            "UPDATE sessions SET capabilities_json = '{{\"answers_prompts_on_return\":true}}' \
             WHERE id = '{id}'"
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

/// A session created with its row written now is found by its id from that write: asked for
/// while its engine is still being built, it is the session `create` answers with.
#[tokio::test(start_paused = true)]
async fn a_session_created_with_its_row_is_found_by_its_id_while_its_engine_is_built() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();

    let mut pending = runtime.create(install.session());
    let id = within(async {
        loop {
            if let Some(id) = store.last_session_id(None).await.expect("reads") {
                return id;
            }
            tokio::task::yield_now().await;
        }
    })
    .await;
    // The row is read as its write commits: the opening resumes from the write first.
    let told = || {
        runtime
            .process
            .registry
            .lock()
            .unwritten
            .iter()
            .any(|resident| resident.handle.id() == Some(id))
    };
    while !told() {
        tokio::task::yield_now().await;
    }
    assert!(
        futures::FutureExt::now_or_never(&mut pending).is_none(),
        "the engine is still being built"
    );
    let asked = runtime.session(id);
    let created = within(pending).await.expect("created");
    assert!(asked.is_same_session_as(&created));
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
        within(handle.enqueue(crate::runtime::handle::NewInboxItem {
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
            matches!(status.state, crate::runtime::event::SessionState::Busy(_)),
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
