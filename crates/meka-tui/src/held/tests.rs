//! The session the screen holds, driven in process: a runtime that serves the sessions a host
//! holds, over a temporary installation, a script for its sessions, and what the holder posts
//! collected in order. Every test paces itself on an event: a post, a request the provider was
//! sent, a run of the background tool reached, or the runtime's own holds; and a wait the runtime's
//! watcher would end is pushed past the test by a poll interval of half an hour.

use std::time::Duration;

use meka_agent::testing::{call, tool_round};
use meka_provider::mock::{MockEvent, MockProvider, MockStopReason, text_round};
use meka_runtime::{
    event::PromptEvent,
    process::{NewSession, RuntimeSettings, RuntimeSetup, Serves, WriteRow},
};
use tokio::sync::{Notify, mpsc};
use tokio_util::sync::CancellationToken;

use super::{super::commands::SlashCommand, *};

/// How long the runtime's watcher waits between its passes over the store, in this installation.
const POLL_INTERVAL: Duration = Duration::from_secs(30 * 60);

/// What every installation here configures.
const CONFIG: &str = "default_profile = \"mock\"\n\n[accounts.mock]\nbackend = \
                      \"openai-chat-completions\"\nbase_url = \"http://127.0.0.1:9/\"\n\n\
                      [profiles.mock]\naccount = \"mock\"\nmodel = \"mock-model\"\n\n\
                      [permissions]\ndefault = \"read\"\nenabled = [\"read\"]\n\n[background]\n\
                      enabled = true\n\n[schedule]\npoll_interval = \"30m\"\n";

/// A tool whose call goes to the background, whose run says it was reached and runs until it is
/// stopped, saying so; or, when it does not `obey`, runs on past its stop.
struct Build {
    reached: Notify,
    stopped: Notify,
    obeys: bool,
}

#[async_trait::async_trait]
impl meka_tools::Tool for Build {
    fn definition(&self) -> meka_provider::ToolDefinition {
        meka_provider::ToolDefinition {
            name: "build".to_string(),
            description: "Build.".to_string(),
            parameters: serde_json::json!({"type": "object", "properties": {}}),
            ..Default::default()
        }
    }

    fn required_permission(&self) -> meka_base::permission::Permission {
        meka_base::permission::Permission::Read
    }

    async fn execute(
        &self,
        _input: serde_json::Value,
        context: meka_tools::ToolContext,
    ) -> Result<meka_tools::ToolOutput> {
        self.reached.notify_one();
        if self.obeys {
            context.cancellation.cancelled().await;
            self.stopped.notify_one();
        } else {
            std::future::pending::<()>().await;
        }
        Err(MekaError::Interrupted)
    }
}

/// A runtime that serves the sessions a host holds, over a temporary installation whose sessions
/// run `rounds`, with `build`.
struct Fixture {
    root: tempfile::TempDir,
    directories: meka_base::paths::Directories,
    runtime: Runtime,
    asked: Asked,
    provider: Arc<MockProvider>,
    build: Arc<Build>,
}

impl Fixture {
    async fn new(rounds: Vec<Vec<MockEvent>>, obeys: bool) -> Self {
        Self::with(rounds, obeys, "").await
    }

    /// The installation, its `config.toml` with `more` after what every one here configures.
    async fn with(rounds: Vec<Vec<MockEvent>>, obeys: bool, more: &str) -> Self {
        let root = tempfile::tempdir().expect("a temporary directory");
        let config = root.path().join("config");
        std::fs::create_dir_all(&config).expect("the config directory");
        std::fs::write(config.join("config.toml"), format!("{CONFIG}{more}")).expect("config");
        let directories =
            meka_base::paths::Directories::new(Some(config), Some(root.path().join("data")));
        let config = resolve(&directories, meka_base::config::CliOverrides::default());
        assert_eq!(config.schedule.poll_interval, POLL_INTERVAL);
        let asked = Asked::new(&config, root.path().to_path_buf());
        let provider = Arc::new(MockProvider::from_rounds(rounds));
        let build = Arc::new(Build {
            reached: Notify::new(),
            stopped: Notify::new(),
            obeys,
        });
        let setup = RuntimeSetup {
            config,
            clock: meka_base::clock::Clock::following_tokio_for_test(
                "2030-01-01T00:00:00Z".parse().expect("a time"),
            ),
            serves: Serves::Held,
            settings: RuntimeSettings {
                idle_release: None,
                delete_when_idle: false,
                max_concurrent_turns: None,
                inbox_retry_ceiling: Duration::from_secs(3600),
                reattach_grace: BACKGROUND_EXIT_GRACE,
                shutdown_grace: BACKGROUND_EXIT_GRACE,
                replay_events: 0,
                default_directory: None,
            },
            serving: None,
            item_error_text: None,
            item_reason_text: None,
            one_shot: false,
            mcp_without_servers: false,
            providers: Some({
                let provider = Arc::clone(&provider);
                Arc::new(move |_| Arc::clone(&provider) as Arc<dyn meka_provider::Provider>)
            }),
            tools: vec![Arc::new(meka_tools::DetachableForTest(
                Arc::clone(&build) as Arc<dyn meka_tools::Tool>
            ))],
        };
        let opened = within(Runtime::open(setup))
            .await
            .expect("the runtime opens");
        Self {
            root,
            directories,
            runtime: opened.runtime,
            asked,
            provider,
            build,
        }
    }

    /// What a run that asks `overrides` asks of the sessions the screen opens.
    fn asked_with(&self, overrides: meka_base::config::CliOverrides) -> Asked {
        Asked::new(
            &resolve(&self.directories, overrides),
            self.root.path().to_path_buf(),
        )
    }

    /// A session whose row is written, let go again.
    async fn stored(&self) -> Uuid {
        let session = within(self.runtime.create(NewSession {
            level: meka_base::permission::Permission::Read,
            approvals: false,
            profile: None,
            project: None,
            directory: self.root.path().to_path_buf(),
            roots: Vec::new(),
            run_roots: Vec::new(),
            readable_roots: Vec::new(),
            answers: meka_runtime::prompt::ClientAnswers::default(),
            write_row: WriteRow::Now,
            token_id: None,
        }))
        .await
        .expect("created");
        let id = session.id().expect("its row");
        within(session.release(Undelivered::Stay))
            .await
            .expect("let go");
        id
    }

    /// The session `resume` names held, or a new one, and the screen it posts to.
    async fn hold(&self, resume: Option<Uuid>) -> (Held, Screen) {
        let mut asked = self.asked.clone();
        asked.resume = resume.map(|id| SessionResume::Id(id.to_string()));
        self.hold_as(asked).await.0
    }

    /// The session `asked` asks for held, the screen it posts to, and the session as it attached.
    async fn hold_as(&self, asked: Asked) -> ((Held, Screen), Box<Snapshot>) {
        let (post, screen) = screen();
        let (held, snapshot) = within(Held::open(self.runtime.clone(), asked, post))
            .await
            .expect("held");
        ((held, screen), snapshot)
    }

    fn store(&self) -> meka_store::Store {
        self.runtime.store_for_test()
    }

    /// The text of what the `nth` request the provider was sent carries.
    fn request(&self, nth: usize) -> String {
        format!("{:?}", self.provider.streams()[nth].messages)
    }

    /// The words of the items open in `session`'s inbox, oldest first.
    async fn waiting(&self, session: Uuid) -> Vec<String> {
        within(self.runtime.catalog().inbox(session))
            .await
            .expect("the inbox reads")
            .into_iter()
            .map(|item| item.body)
            .collect()
    }
}

fn resolve(
    directories: &meka_base::paths::Directories,
    overrides: meka_base::config::CliOverrides,
) -> ResolvedConfig {
    ResolvedConfig::resolve(
        overrides,
        &meka_base::config::Environment::default(),
        directories,
    )
}

/// What the holder posted, as the screen reads it: each post described, in order.
struct Screen {
    posts: mpsc::UnboundedReceiver<Posted>,
    seen: Vec<String>,
}

fn screen() -> (Post, Screen) {
    let (sender, posts) = mpsc::unbounded_channel();
    let post: Post = Arc::new(move |posted| {
        if let Err(unread) = sender.send(posted) {
            drop(unread);
        }
    });
    (post, Screen {
        posts,
        seen: Vec::new(),
    })
}

impl Screen {
    /// Read posts until one `wanted` takes, which is handed back.
    async fn until(&mut self, wanted: impl Fn(&Posted) -> bool) -> Posted {
        within(async {
            loop {
                let posted = self.posts.recv().await.expect("the holder posts");
                self.seen.push(describe(&posted));
                if wanted(&posted) {
                    return posted;
                }
            }
        })
        .await
    }

    /// Read posts until one described as `described` has been read, now or before: where it is.
    async fn saw(&mut self, described: &str) -> usize {
        if let Some(at) = self.at(described) {
            return at;
        }
        self.until(|posted| describe(posted) == described).await;
        self.seen.len() - 1
    }

    /// Read posts until `times` described as `described` have been read.
    async fn saw_times(&mut self, described: &str, times: usize) {
        while self.seen.iter().filter(|seen| *seen == described).count() < times {
            self.until(|posted| describe(posted) == described).await;
        }
    }

    fn at(&self, described: &str) -> Option<usize> {
        self.seen.iter().position(|seen| seen == described)
    }

    /// What was posted and not read yet, read now.
    fn read_what_was_posted(&mut self) {
        while let Ok(posted) = self.posts.try_recv() {
            self.seen.push(describe(&posted));
        }
    }

    /// Read posts until the end of a switch, which is handed back.
    async fn switch_ended(&mut self) -> Option<Box<Switched>> {
        match self
            .until(|posted| matches!(posted, Posted::SwitchEnded(_)))
            .await
        {
            Posted::SwitchEnded(moved) => moved,
            _ => unreachable!("until hands back what it waited for"),
        }
    }

    /// Read posts until a press's stop is answered, with what it found.
    async fn stopped(&mut self) -> Option<Uuid> {
        match self
            .until(|posted| matches!(posted, Posted::Stopped(_)))
            .await
        {
            Posted::Stopped(found) => found,
            _ => unreachable!("until hands back what it waited for"),
        }
    }

    /// Read posts until a start is admitted, with the turn's id.
    async fn admitted(&mut self) -> Uuid {
        match self
            .until(|posted| matches!(posted, Posted::Admitted(_)))
            .await
        {
            Posted::Admitted(turn) => turn,
            _ => unreachable!("until hands back what it waited for"),
        }
    }
}

/// Ctrl+C on the screen: the press, its answer read, and the rung the holder climbs to.
async fn press(held: &mut Held, screen: &mut Screen) -> Escalation {
    held.press();
    let found = screen.stopped().await;
    held.stopped(found)
        .expect("a press alone is counted on its answer")
}

fn describe(posted: &Posted) -> String {
    match posted {
        Posted::Read {
            generation,
            read: Read::Event(event),
        } => format!("{generation}: {}", event_name(event)),
        Posted::Read {
            generation,
            read: Read::Note(note),
        } => format!("{generation}: note: {note}"),
        Posted::Admitted(_) => "admitted".to_string(),
        Posted::StartRefused => "start refused".to_string(),
        Posted::Queued(_) => "queued".to_string(),
        Posted::Stopped(found) => format!(
            "stopped {}",
            if found.is_some() { "a turn" } else { "none" }
        ),
        Posted::Done => "done".to_string(),
        Posted::Reply(text) => format!("reply: {text}"),
        Posted::Show(text) => format!("show: {text}"),
        Posted::Hint(text) => format!("hint: {text}"),
        Posted::Item(item) => match &**item {
            Item::SessionId { label, id } => format!("row: {label}: {id}"),
            Item::Notice { text, .. } => format!("notice: {text}"),
            Item::Error(text) => format!("error: {text}"),
            item => format!("item: {item:?}"),
        },
        Posted::SwitchEnded(Some(_)) => "moved".to_string(),
        Posted::SwitchEnded(None) => "stayed".to_string(),
        Posted::Gone(id) => format!("gone: {id}"),
        Posted::Rendered(Some(_)) => "rendered".to_string(),
        Posted::Rendered(None) => "render refused".to_string(),
    }
}

fn event_name(event: &Event) -> String {
    match event {
        Event::Attached(_) => "attached".to_string(),
        Event::Turn(TurnEvent::Started(_)) => "started".to_string(),
        Event::Turn(TurnEvent::Ended(closing)) => format!("ended {:?}", closing.ending.status),
        Event::Closed => "closed".to_string(),
        _ => "event".to_string(),
    }
}

/// `future`, which must end: under a paused clock the bound is reached only when nothing else can
/// run, which is a deadlock.
async fn within<T>(future: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(3600), future)
        .await
        .expect("the holder does not wait forever")
}

/// A reply that streams some words and holds until it is stopped.
fn held_reply(gate: &CancellationToken) -> Vec<MockEvent> {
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

/// A reply a stop does not cut short: the turn is still unwinding long after it.
fn unwinding() -> Vec<MockEvent> {
    vec![
        MockEvent::Text {
            text: "partial".to_string(),
        },
        MockEvent::Stall { ms: 86_400_000 },
        MockEvent::MessageEnd {
            stop_reason: MockStopReason::EndTurn,
        },
    ]
}

/// A turn whose first round sends `build` to the background, and whose second is `then`.
fn building_then(then: Vec<MockEvent>) -> Vec<Vec<MockEvent>> {
    vec![
        tool_round(vec![call(
            "c1",
            "build",
            serde_json::json!({"background": true}),
        )]),
        then,
    ]
}

/// Answer the start just asked of the session `held` holds only once its turn's first request is
/// out. What the holder leaves on that answer, a followup, then arrives past the turn's opening:
/// an opening takes whatever waits as it reads, so one left as the turn opens rides it or waits for
/// the next turn as the two happen to run.
async fn answer_the_start_past_its_opening(held: &Held, fixture: &Fixture) {
    let go_on = held.session().stall_for_test();
    within(fixture.provider.streams_reach(1)).await;
    go_on.send(()).expect("the session is stalled");
}

fn words(text: &str) -> Typed {
    Typed::Words(text.to_string())
}

fn sent(text: &str) -> TurnInput {
    TurnInput::sent(
        vec![ContentBlock::Text {
            text: text.to_string(),
            provider_fields: None,
        }],
        Vec::new(),
    )
    .expect("words")
}

/// An item someone other than the screen leaves for `session`, sent now.
fn left_elsewhere(session: &SessionHandle, words: &str) -> meka_runtime::handle::Pending<Enqueued> {
    session.enqueue(NewInboxItem {
        class: InboxClass::Steer,
        source: Some("elsewhere".to_string()),
        body: words.to_string(),
        key: None,
    })
}

// A change of session.

/// A switch opens the session it moves to before it lets go of the one held: the session left
/// closes only after the switch has ended on the other.
#[tokio::test(start_paused = true)]
async fn a_switch_opens_the_session_moved_to_before_it_lets_go_of_the_one_held() {
    let fixture = Fixture::new(Vec::new(), true).await;
    let other = fixture.stored().await;
    let (mut held, mut screen) = fixture.hold(None).await;
    held.switch(SwitchTo::Resume(other));
    let moved = screen.switch_ended().await.expect("moved");
    assert_eq!(moved.snapshot.session.id(), Some(other));
    let moved_at = screen.seen.len() - 1;
    assert!(!held.switch_ended(Some(moved)));
    screen.saw("done").await;
    let closed_at = screen.saw("0: closed").await;
    assert!(moved_at < closed_at, "{:#?}", screen.seen);
    assert_eq!(held.generation(), 1);
    assert_eq!(held.session().id(), Some(other));
}

/// A switch whose open is refused leaves the session held as it was: still answering, still read
/// under its generation, and nothing of it moved.
#[tokio::test(start_paused = true)]
async fn a_refused_open_leaves_the_session_held_as_it_was() {
    let fixture = Fixture::new(vec![text_round("Still here.")], true).await;
    let (first, other) = (fixture.stored().await, fixture.stored().await);
    // Held as another process holds it.
    let _lock = fixture.store().lock_session(other).expect("locked");
    let (mut held, mut screen) = fixture.hold(Some(first)).await;
    held.switch(SwitchTo::Resume(other));
    assert!(screen.switch_ended().await.is_none());
    screen.saw("done").await;
    assert!(
        screen
            .seen
            .contains(&"reply: open in another Meka process".to_string()),
        "said without the id its row shows: {:#?}",
        screen.seen
    );
    assert!(!held.switch_ended(None));
    assert_eq!(held.generation(), 0);
    let status = within(held.session().status()).await.expect("it answers");
    assert_eq!(status.record.id(), Some(first));
    held.start(words("still here?"));
    screen.saw("admitted").await;
    screen.saw("0: ended Succeeded").await;
}

/// A resume of the session held is answered so, and the session stays held and answering.
#[tokio::test(start_paused = true)]
async fn a_resume_of_the_session_held_is_already_on_it() {
    let fixture = Fixture::new(Vec::new(), true).await;
    let first = fixture.stored().await;
    let (mut held, mut screen) = fixture.hold(Some(first)).await;
    held.switch(SwitchTo::Resume(first));
    assert!(screen.switch_ended().await.is_none());
    screen.saw("done").await;
    assert!(
        screen
            .seen
            .contains(&"reply: Already on this session".to_string()),
        "{:#?}",
        screen.seen
    );
    assert!(!held.switch_ended(None));
    within(held.session().status()).await.expect("it answers");
}

/// A resume of a session another process removed since the sessions screen listed it is posted
/// as the session gone, ahead of the switch's end, and in no sentence of the holder's: the
/// screen takes it off its list. The session held stays held.
#[tokio::test(start_paused = true)]
async fn a_resume_of_a_session_no_longer_stored_posts_it_as_gone() {
    let fixture = Fixture::new(Vec::new(), true).await;
    let (first, other) = (fixture.stored().await, fixture.stored().await);
    within(fixture.runtime.catalog().delete(other))
        .await
        .expect("removed elsewhere");
    let (mut held, mut screen) = fixture.hold(Some(first)).await;
    held.switch(SwitchTo::Resume(other));
    assert!(screen.switch_ended().await.is_none());
    screen.saw("done").await;
    let gone_at = screen.at(&format!("gone: {other}"));
    assert!(
        gone_at.is_some() && gone_at < screen.at("stayed"),
        "{:#?}",
        screen.seen
    );
    assert!(
        !screen.seen.iter().any(|seen| seen.starts_with("reply")),
        "{:#?}",
        screen.seen
    );
    assert!(!held.switch_ended(None));
    assert_eq!(held.session().id(), Some(first));
}

/// A switch for the removal of the session held moves the screen to a new session with no row
/// yet, in the directory the screen was launched in, as a run that names no session opens one,
/// and names it in no row. The session left is then the catalog's to remove, asked as the screen
/// asks: once the switch has ended, while the holder may still be letting the session go.
#[tokio::test(start_paused = true)]
async fn a_switch_for_a_removal_leaves_the_session_held_to_be_removed() {
    let fixture = Fixture::new(vec![text_round("On the new one.")], true).await;
    let first = fixture.stored().await;
    let (mut held, mut screen) = fixture.hold(Some(first)).await;
    held.switch(SwitchTo::Remove);
    let moved = screen.switch_ended().await.expect("moved");
    assert_eq!(moved.snapshot.session.id(), None);
    // As a session holds its directory: the OS's own spelling of it, which on macOS resolves the
    // temporary directory's symlink into `/private`.
    assert_eq!(
        moved.snapshot.session.settings.directory,
        meka_base::workspace::canonical_for_test(fixture.root.path())
    );
    assert!(!held.switch_ended(Some(moved)));
    assert_eq!(held.generation(), 1);
    within(fixture.runtime.catalog().delete(first))
        .await
        .expect("removed");
    screen.saw("done").await;
    assert!(
        !screen.seen.iter().any(|seen| seen.starts_with("row:")),
        "{:#?}",
        screen.seen
    );
    assert!(matches!(
        within(fixture.runtime.catalog().delete(first)).await,
        Err(MekaError::SessionNotFound(gone)) if gone == first
    ));
    held.start(words("hello"));
    screen.saw("admitted").await;
    screen.saw("1: ended Succeeded").await;
    assert!(held.session().id().is_some_and(|id| id != first));
}

/// `/fork` of a session with no row yet has nothing to copy.
#[tokio::test(start_paused = true)]
async fn a_fork_of_a_session_with_no_row_has_no_session_to_fork() {
    let fixture = Fixture::new(Vec::new(), true).await;
    let (mut held, mut screen) = fixture.hold(None).await;
    held.switch(SwitchTo::Fork);
    assert!(screen.switch_ended().await.is_none());
    assert!(
        screen
            .seen
            .contains(&"reply: No active session to fork".to_string()),
        "{:#?}",
        screen.seen
    );
}

/// A switch is refused while the session held runs a turn, one it opened itself an instant before
/// included: asked behind every command sent before it, in the busy refusal's words.
#[tokio::test(start_paused = true)]
async fn a_switch_is_refused_while_the_session_held_is_busy() {
    let gate = CancellationToken::new();
    let fixture = Fixture::new(vec![held_reply(&gate)], true).await;
    let (first, other) = (fixture.stored().await, fixture.stored().await);
    let (mut held, mut screen) = fixture.hold(Some(first)).await;
    let go_on = held.session().stall_for_test();
    // Served first once the session goes on: it opens a turn on it.
    let left = left_elsewhere(held.session(), "waiting");
    held.switch(SwitchTo::Resume(other));
    go_on.send(()).expect("the session is stalled");
    within(left).await.expect("left");
    assert!(screen.switch_ended().await.is_none(), "{:#?}", screen.seen);
    let refusal = format!("reply: {}", Request::Resume.busy_refusal());
    assert!(screen.seen.contains(&refusal), "{:#?}", screen.seen);
    assert_eq!(held.session().id(), Some(first));
}

/// A command the holder answers that meets a turn the session opened an instant before it is
/// refused as busy, by its own name, whatever door the session refuses it through; and
/// `/compact` with nothing stored says there is no session yet. Asked of the holder directly:
/// the screen's own check of a busy screen is not what is held here.
#[tokio::test(start_paused = true)]
async fn a_command_that_meets_a_turn_in_flight_is_refused_by_its_name() {
    let gate = CancellationToken::new();
    let fixture = Fixture::new(vec![held_reply(&gate)], true).await;
    let first = fixture.stored().await;
    let (mut held, mut screen) = fixture.hold(Some(first)).await;
    let asked = |held: &Held| super::super::commands::Asking {
        runtime: held.runtime().clone(),
        session: held.session().clone(),
        sender: tokio::sync::mpsc::unbounded_channel().0,
        launch_cwd: fixture.root.path().to_path_buf(),
        directory: fixture.root.path().to_path_buf(),
    };
    let answered = |posted: Vec<Posted>| posted.iter().map(describe).collect::<Vec<_>>();
    held.start(words("go"));
    screen.saw("0: started").await;
    for (command, word) in [
        (SlashCommand::Rewind(None), "/rewind"),
        (SlashCommand::Compact(None), "/compact"),
    ] {
        let posted = within(super::super::commands::answer(command, asked(&held))).await;
        assert_eq!(answered(posted), [format!(
            "reply: {}",
            Request::Command(word).busy_refusal()
        )]);
    }
    held.switch(SwitchTo::Fork);
    assert!(screen.switch_ended().await.is_none());
    let refusal = format!("reply: {}", Request::Command("/fork").busy_refusal());
    assert!(screen.seen.contains(&refusal), "{:#?}", screen.seen);
    gate.cancel();
    let (new, _screen) = fixture.hold(None).await;
    let posted = within(super::super::commands::answer(
        SlashCommand::Compact(None),
        asked(&new),
    ))
    .await;
    assert_eq!(answered(posted), ["reply: No active session yet"]);
}

/// A switch is refused while a run of the held session's runs, in the screen's sentence, and the
/// run goes on.
#[tokio::test(start_paused = true)]
async fn a_switch_is_refused_while_a_background_task_runs() {
    let fixture = Fixture::new(building_then(text_round("Started.")), true).await;
    let (first, other) = (fixture.stored().await, fixture.stored().await);
    let (mut held, mut screen) = fixture.hold(Some(first)).await;
    held.start(words("build"));
    screen.saw("0: ended Succeeded").await;
    held.switch(SwitchTo::Resume(other));
    assert!(screen.switch_ended().await.is_none());
    assert!(
        screen.seen.contains(
            &"reply: 1 background task(s) still running; stop them with `/task cancel --all` \
              before switching sessions"
                .to_string()
        ),
        "{:#?}",
        screen.seen
    );
    // The removal of the session held is a switch too, and says what the run holds up.
    assert!(!held.switch_ended(None));
    held.switch(SwitchTo::Remove);
    assert!(screen.switch_ended().await.is_none());
    assert!(
        screen.seen.contains(
            &"reply: 1 background task(s) still running; stop them with `/task cancel --all` \
              before removing the active session"
                .to_string()
        ),
        "{:#?}",
        screen.seen
    );
    assert_eq!(held.session().live().tasks_running, 1);
    assert_eq!(held.session().id(), Some(first));
}

/// A second switch asked while one is under way is refused, and the first ends as it would have.
#[tokio::test(start_paused = true)]
async fn a_second_switch_asked_during_one_is_refused() {
    let fixture = Fixture::new(Vec::new(), true).await;
    let (first, other, third) = (
        fixture.stored().await,
        fixture.stored().await,
        fixture.stored().await,
    );
    let (mut held, mut screen) = fixture.hold(Some(first)).await;
    let go_on = held.session().stall_for_test();
    held.switch(SwitchTo::Resume(other));
    held.switch(SwitchTo::Resume(third));
    screen
        .saw("reply: Cannot resume a session while the resume is under way")
        .await;
    go_on.send(()).expect("the session is stalled");
    let moved = screen.switch_ended().await.expect("moved");
    assert_eq!(moved.snapshot.session.id(), Some(other));
    held.switch_ended(Some(moved));
    assert_eq!(held.session().id(), Some(other));
    assert_eq!(held.generation(), 1);
}

/// Words said while a switch is under way start on the session the switch ends on, as a turn:
/// nothing is left for the session let go, nor waits in an inbox.
#[tokio::test(start_paused = true)]
async fn words_said_during_a_switch_start_on_the_session_it_ends_on() {
    let fixture = Fixture::new(vec![text_round("Said there.")], true).await;
    let (first, other) = (fixture.stored().await, fixture.stored().await);
    let (mut held, mut screen) = fixture.hold(Some(first)).await;
    // The switch waits at the held session's status while the words are said.
    let go_on = held.session().stall_for_test();
    held.switch(SwitchTo::Resume(other));
    held.start(words("say it there"));
    go_on.send(()).expect("the session is stalled");
    let moved = screen.switch_ended().await;
    assert!(held.switch_ended(moved));
    screen.saw("admitted").await;
    screen.saw("1: ended Succeeded").await;
    assert_eq!(fixture.provider.streams()[0].session_id, Some(other));
    assert!(fixture.request(0).contains("say it there"));
    for session in [first, other] {
        assert!(fixture.waiting(session).await.is_empty());
    }
}

/// Words left for the session while a switch is under way, as Enter leaves them during a turn,
/// wait for the session the switch ends on too.
#[tokio::test(start_paused = true)]
async fn words_left_during_a_switch_wait_for_the_session_it_ends_on() {
    let fixture = Fixture::new(vec![text_round("Read there.")], true).await;
    let (first, other) = (fixture.stored().await, fixture.stored().await);
    let (mut held, mut screen) = fixture.hold(Some(first)).await;
    let go_on = held.session().stall_for_test();
    held.switch(SwitchTo::Resume(other));
    held.enqueue(InboxClass::Steer, "left meanwhile".to_string());
    go_on.send(()).expect("the session is stalled");
    let moved = screen.switch_ended().await;
    assert!(held.switch_ended(moved));
    screen.saw("1: ended Succeeded").await;
    assert_eq!(fixture.provider.streams()[0].session_id, Some(other));
    assert!(fixture.request(0).contains("left meanwhile"));
    assert!(fixture.waiting(first).await.is_empty());
}

/// Words said during a switch that is refused start on the session held, as a turn.
#[tokio::test(start_paused = true)]
async fn words_said_during_a_refused_switch_start_on_the_session_held() {
    let fixture = Fixture::new(vec![text_round("Said here.")], true).await;
    let (first, other) = (fixture.stored().await, fixture.stored().await);
    let _lock = fixture.store().lock_session(other).expect("locked");
    let (mut held, mut screen) = fixture.hold(Some(first)).await;
    let go_on = held.session().stall_for_test();
    held.switch(SwitchTo::Resume(other));
    held.start(words("say it here"));
    go_on.send(()).expect("the session is stalled");
    assert!(screen.switch_ended().await.is_none());
    assert!(held.switch_ended(None));
    screen.saw("admitted").await;
    screen.saw("0: ended Succeeded").await;
    assert_eq!(fixture.provider.streams()[0].session_id, Some(first));
    assert!(fixture.request(0).contains("say it here"));
}

/// Two things said during a switch: the first is the turn, the second a followup left once the
/// turn is admitted, which the turn the session opens behind that one reads.
#[tokio::test(start_paused = true)]
async fn the_second_thing_said_during_a_switch_is_a_followup_of_the_first() {
    let gate = CancellationToken::new();
    let fixture = Fixture::new(vec![held_reply(&gate), text_round("Two.")], true).await;
    let (first, other) = (fixture.stored().await, fixture.stored().await);
    let (mut held, mut screen) = fixture.hold(Some(first)).await;
    let go_on = held.session().stall_for_test();
    held.switch(SwitchTo::Resume(other));
    held.start(words("the first"));
    held.start(words("the second"));
    go_on.send(()).expect("the session is stalled");
    let moved = screen.switch_ended().await;
    assert!(held.switch_ended(moved));
    answer_the_start_past_its_opening(&held, &fixture).await;
    let admitted = screen.saw("admitted").await;
    assert!(admitted < screen.saw("queued").await, "{:#?}", screen.seen);
    gate.cancel();
    screen.saw_times("1: ended Succeeded", 2).await;
    assert!(fixture.request(0).contains("the first"));
    assert!(fixture.request(1).contains("the second"));
    assert!(fixture.waiting(other).await.is_empty());
}

/// Words said while an invocation renders ride behind it: the invocation is the turn, and the
/// words, left once its start is admitted, a followup the turn the session opens behind it reads.
#[tokio::test(start_paused = true)]
async fn words_said_during_a_render_ride_behind_the_invocation() {
    let gate = CancellationToken::new();
    let fixture = Fixture::new(vec![held_reply(&gate), text_round("Said.")], true).await;
    let first = fixture.stored().await;
    let (mut held, mut screen) = fixture.hold(Some(first)).await;
    let (render, rendering) = oneshot::channel::<()>();
    held.invoke("/skill brief".to_string(), async move {
        rendering.await.ok();
        Ok(sent("the invocation"))
    });
    held.start(words("said meanwhile"));
    render.send(()).expect("the render waits");
    let rendered = match screen
        .until(|posted| matches!(posted, Posted::Rendered(_)))
        .await
    {
        Posted::Rendered(rendered) => rendered,
        _ => unreachable!("until hands back what it waited for"),
    };
    assert_eq!(held.rendered(rendered), RenderStarted::Invocation);
    answer_the_start_past_its_opening(&held, &fixture).await;
    let admitted = screen.saw("admitted").await;
    assert!(admitted < screen.saw("queued").await, "{:#?}", screen.seen);
    gate.cancel();
    screen.saw_times("0: ended Succeeded", 2).await;
    screen.saw_times("done", 2).await;
    assert!(fixture.request(0).contains("the invocation"));
    assert!(fixture.request(1).contains("said meanwhile"));
    assert!(fixture.waiting(first).await.is_empty());
}

/// Words said while an invocation renders that is then refused start on the session held, as
/// after a switch refused: the refusal is said, and the words are the turn.
#[tokio::test(start_paused = true)]
async fn words_said_during_a_refused_render_start_on_the_session_held() {
    let fixture = Fixture::new(vec![text_round("Said.")], true).await;
    let first = fixture.stored().await;
    let (mut held, mut screen) = fixture.hold(Some(first)).await;
    let (render, rendering) = oneshot::channel::<()>();
    held.invoke("/skill brief".to_string(), async move {
        rendering.await.ok();
        Err(Some("No skill named 'brief'".to_string()))
    });
    held.start(words("said meanwhile"));
    render.send(()).expect("the render waits");
    screen.saw("reply: No skill named 'brief'").await;
    let rendered = match screen
        .until(|posted| matches!(posted, Posted::Rendered(_)))
        .await
    {
        Posted::Rendered(rendered) => rendered,
        _ => unreachable!("until hands back what it waited for"),
    };
    assert!(rendered.is_none());
    assert_eq!(held.rendered(rendered), RenderStarted::Words);
    screen.saw("admitted").await;
    screen.saw("0: ended Succeeded").await;
    assert!(fixture.request(0).contains("said meanwhile"));
}

/// A press while an invocation renders stops the render, as it stops a turn: the press found
/// something to stop, no turn is opened on the invocation once its render would have ended, and
/// the screen is told as of a turn stopped before it said anything, then of a render refused.
#[tokio::test(start_paused = true)]
async fn a_press_while_an_invocation_renders_stops_the_render() {
    let fixture = Fixture::new(vec![text_round("Invoked.")], true).await;
    let first = fixture.stored().await;
    let (mut held, mut screen) = fixture.hold(Some(first)).await;
    let gate = CancellationToken::new();
    let render = gate.clone();
    held.invoke("/skill brief".to_string(), async move {
        render.cancelled().await;
        Ok(sent("the invocation"))
    });
    held.press();
    gate.cancel();
    let (mut rendered, mut found) = (None, None);
    while rendered.is_none() || found.is_none() {
        match screen
            .until(|posted| matches!(posted, Posted::Rendered(_) | Posted::Stopped(_)))
            .await
        {
            Posted::Rendered(ended) => rendered = Some(ended),
            Posted::Stopped(stopped) => found = Some(stopped),
            _ => unreachable!("until hands back what it waited for"),
        }
    }
    let found = found.flatten();
    assert!(found.is_some(), "the press found the render to stop");
    assert_eq!(held.stopped(found), Some(Escalation::CancelTurn));
    let rendered = rendered.flatten();
    assert!(rendered.is_none(), "{:#?}", screen.seen);
    assert_eq!(
        held.rendered(rendered),
        RenderStarted::Nothing,
        "nothing is started"
    );
    let done = screen.saw("done").await;
    let interrupted = screen.at("notice: Interrupted").expect("the stop is said");
    let refused = screen
        .at("render refused")
        .expect("the render ends refused");
    assert!(
        interrupted < refused && refused < done,
        "{:#?}",
        screen.seen
    );
    let turns = within(fixture.runtime.catalog().turns(first, None, usize::MAX))
        .await
        .expect("the turns read");
    assert!(turns.turns.is_empty(), "no turn opened");
    assert!(
        fixture.provider.streams().is_empty(),
        "the provider was asked nothing"
    );
}

/// A press after a render has ended and before the screen took what it rendered stops it all the
/// same: the render was under way for as long as the screen waited on it.
#[tokio::test(start_paused = true)]
async fn a_press_before_the_screen_takes_a_render_stops_it() {
    let fixture = Fixture::new(vec![text_round("Invoked.")], true).await;
    let first = fixture.stored().await;
    let (mut held, mut screen) = fixture.hold(Some(first)).await;
    held.invoke("/skill brief".to_string(), async move {
        Ok(sent("the invocation"))
    });
    let rendered = match screen
        .until(|posted| matches!(posted, Posted::Rendered(_)))
        .await
    {
        Posted::Rendered(rendered) => rendered,
        _ => unreachable!("until hands back what it waited for"),
    };
    assert!(rendered.is_some());
    held.press();
    assert_eq!(
        held.rendered(rendered),
        RenderStarted::Nothing,
        "nothing is started"
    );
    screen.saw("notice: Interrupted").await;
    assert!(
        screen.stopped().await.is_some(),
        "the press found the render to stop"
    );
    let turns = within(fixture.runtime.catalog().turns(first, None, usize::MAX))
        .await
        .expect("the turns read");
    assert!(turns.turns.is_empty(), "no turn opened");
}

/// Words held through a switch keep the order they were said in, when the first's start meets a
/// turn the session opened on what waited and becomes a followup itself.
#[tokio::test(start_paused = true)]
async fn words_held_through_a_switch_keep_their_order() {
    let gate = CancellationToken::new();
    let fixture = Fixture::new(vec![held_reply(&gate)], true).await;
    let (first, other) = (fixture.stored().await, fixture.stored().await);
    let (mut held, mut screen) = fixture.hold(Some(first)).await;
    let go_on = held.session().stall_for_test();
    let left = left_elsewhere(held.session(), "waiting");
    held.switch(SwitchTo::Resume(other));
    held.start(words("one"));
    held.start(words("two"));
    go_on.send(()).expect("the session is stalled");
    within(left).await.expect("left");
    assert!(screen.switch_ended().await.is_none());
    assert!(held.switch_ended(None));
    screen.saw_times("done", 2).await;
    let waiting: Vec<String> = fixture
        .waiting(first)
        .await
        .into_iter()
        .filter(|body| body != "waiting")
        .collect();
    assert_eq!(waiting, ["one", "two"], "{:#?}", screen.seen);
}

/// A switch asked right behind a cancel of the held session's tasks sees the cancel: what it would
/// stop is asked of the session behind the cancel, not read off what the session showed before.
#[tokio::test(start_paused = true)]
async fn a_switch_right_behind_a_cancel_of_the_tasks_is_made() {
    let fixture = Fixture::new(building_then(text_round("Started.")), true).await;
    let (first, other) = (fixture.stored().await, fixture.stored().await);
    let (mut held, mut screen) = fixture.hold(Some(first)).await;
    held.start(words("build"));
    screen.saw("0: ended Succeeded").await;
    assert_eq!(held.session().live().tasks_running, 1);
    let go_on = held.session().stall_for_test();
    let canceled = fixture.runtime.tasks().cancel_every(first);
    held.switch(SwitchTo::Resume(other));
    go_on.send(()).expect("the session is stalled");
    assert!(screen.switch_ended().await.is_some(), "{:#?}", screen.seen);
    assert_eq!(within(canceled).await.expect("canceled"), 1);
}

/// A turn the session left opens on what waited, between the switch's look at it and its let-go,
/// is stopped so that what it was opened on stays waiting.
#[tokio::test(start_paused = true)]
async fn a_turn_the_session_left_opened_during_a_switch_leaves_its_items_waiting() {
    let gate = CancellationToken::new();
    // Held before anything streams: the provider has not accepted what the turn read.
    let fixture = Fixture::new(vec![vec![MockEvent::Hold { gate: gate.clone() }]], true).await;
    let first = fixture.stored().await;
    let (mut held, mut screen) = fixture.hold(Some(first)).await;
    let (copied, go_on) = held.session().hold_the_next_flight_for_test();
    held.switch(SwitchTo::Fork);
    within(copied).await.expect("the copy is made");
    // Taken while the fork is in flight; the session opens a turn on it as the fork ends.
    let item = within(left_elsewhere(held.session(), "meanwhile"))
        .await
        .expect("left")
        .item
        .id;
    go_on.send(()).expect("the fork is held");
    assert!(screen.switch_ended().await.is_some(), "{:#?}", screen.seen);
    screen.saw("0: ended Canceled").await;
    screen.saw("done").await;
    let waiting = within(fixture.runtime.catalog().inbox(first))
        .await
        .expect("the inbox reads");
    assert!(
        waiting.iter().any(|waiting| waiting.id == item),
        "{waiting:?}"
    );
}

/// `/fork` whose copy is made and whose open is then refused, here because the copy's row names a
/// profile the configuration lost, says why and stays on the original, and leaves no copy.
#[tokio::test(start_paused = true)]
async fn a_fork_whose_copy_cannot_be_opened_stays_on_the_original_and_leaves_no_copy() {
    let fixture = Fixture::new(Vec::new(), true).await;
    let first = fixture.stored().await;
    let (mut held, mut screen) = fixture.hold(Some(first)).await;
    let (copied, go_on) = held.session().hold_the_next_flight_for_test();
    held.switch(SwitchTo::Fork);
    within(copied).await.expect("the copy is made");
    let store = fixture.store();
    let copy: Uuid = within(store.all_session_ids())
        .await
        .expect("the sessions read")
        .iter()
        .map(|id| id.parse().expect("an id"))
        .find(|id| *id != first)
        .expect("the copy");
    within(store.update_session(copy, meka_store::SessionPatch {
        profile: Some("gone".to_string()),
        ..meka_store::SessionPatch::default()
    }))
    .await
    .expect("moved");
    go_on.send(()).expect("the fork is held");
    assert!(screen.switch_ended().await.is_none());
    let reply = format!(
        "reply: {}\nStaying in the original",
        MekaError::ProfileNotConfigured {
            name: "gone".to_string(),
            known: vec!["mock".to_string()],
        }
    );
    assert!(screen.seen.contains(&reply), "{:#?}", screen.seen);
    assert!(!held.switch_ended(None));
    assert_eq!(held.session().id(), Some(first));
    assert_eq!(
        within(store.all_session_ids())
            .await
            .expect("the sessions read"),
        [first.to_string()]
    );
}

/// The row that names the session the screen moved to comes behind the end of the switch and
/// ahead of anything the session moved to tells: "Resuming session" when configured, "Forked
/// session" always.
#[tokio::test(start_paused = true)]
async fn the_row_naming_the_session_moved_to_comes_behind_the_switch() {
    let fixture = Fixture::new(vec![text_round("Here."), text_round("There.")], true).await;
    let (first, other) = (fixture.stored().await, fixture.stored().await);
    let mut asked = fixture.asked.clone();
    asked.resume = Some(SessionResume::Id(first.to_string()));
    asked.announce_resume = true;
    let ((mut held, mut screen), _) = fixture.hold_as(asked).await;
    held.switch(SwitchTo::Resume(other));
    let moved = screen.switch_ended().await;
    let row = format!("row: Resuming session: {other}");
    let named_at = screen.saw(&row).await;
    assert_eq!(screen.at("moved"), Some(named_at - 1), "{:#?}", screen.seen);
    held.switch_ended(moved);
    screen.saw("done").await;
    held.start(words("here"));
    assert!(named_at < screen.saw("1: started").await);
    screen.saw("1: ended Succeeded").await;
    held.switch(SwitchTo::Fork);
    let moved = screen.switch_ended().await.expect("forked");
    let copy = moved.snapshot.session.id().expect("the copy's row");
    assert_eq!(
        screen.saw(&format!("row: Forked session: {copy}")).await,
        screen.seen.len() - 1
    );
}

// Starts.

/// Words whose start a turn the session opened itself an instant earlier took the place of become
/// a followup, as words typed during a turn do, and the screen is told the item they became.
#[tokio::test(start_paused = true)]
async fn words_a_turn_the_session_opened_took_the_place_of_become_a_followup() {
    let gate = CancellationToken::new();
    let fixture = Fixture::new(vec![held_reply(&gate)], true).await;
    let first = fixture.stored().await;
    let (mut held, mut screen) = fixture.hold(Some(first)).await;
    let go_on = held.session().stall_for_test();
    // Served first once the session goes on: it opens a turn on what it left.
    held.enqueue(InboxClass::Steer, "first".to_string());
    held.start(words("hello"));
    go_on.send(()).expect("the session is stalled");
    screen.saw("done").await;
    assert!(screen.at("admitted").is_none(), "{:#?}", screen.seen);
    let waiting = within(fixture.runtime.catalog().inbox(first))
        .await
        .expect("the inbox reads");
    assert!(
        waiting
            .iter()
            .any(|item| item.class == InboxClass::Followup && item.body == "hello"),
        "{waiting:?}"
    );
    assert_eq!(
        screen.seen.iter().filter(|seen| *seen == "queued").count(),
        2,
        "{:#?}",
        screen.seen
    );
}

/// An image or an invocation the session refuses because a rewind, a fork or an export of it is
/// under way is told to wait for that: no turn runs, and the refusal names none.
#[tokio::test(start_paused = true)]
async fn a_start_refused_for_an_edit_under_way_names_the_edit() {
    let fixture = Fixture::new(Vec::new(), true).await;
    let first = fixture.stored().await;
    let (mut held, mut screen) = fixture.hold(Some(first)).await;
    let (there, go_on) = held.session().hold_the_next_flight_for_test();
    let exported = fixture.runtime.catalog().export(first);
    within(there).await.expect("the export's task holds");

    held.start(Typed::Images(sent("look")));
    held.start(Typed::Invocation {
        input: sent("a skill"),
        line: "/skill demo".to_string(),
    });
    screen.saw_times("done", 2).await;

    assert_eq!(screen.seen, [
        "start refused",
        "reply: An image goes with the next prompt; wait for a rewind, fork or export to end",
        "done",
        "start refused",
        "reply: `/skill` cannot run while a rewind, fork or export is under way",
        "done"
    ]);
    drop(go_on);
    within(exported).await.expect("exported");
}

/// An image or an invocation is refused while a switch is under way, in a sentence naming the
/// switch, and when a turn the session opened took its place, in one naming the turn, each said to
/// be refused and then `Done`; a start the session refuses for another reason is an error row.
#[tokio::test(start_paused = true)]
async fn a_start_refused_says_why_and_is_done() {
    let gate = CancellationToken::new();
    let fixture = Fixture::new(vec![held_reply(&gate)], true).await;
    let (first, other) = (fixture.stored().await, fixture.stored().await);
    let (mut held, mut screen) = fixture.hold(Some(first)).await;
    let go_on = held.session().stall_for_test();
    held.switch(SwitchTo::Resume(other));
    held.start(Typed::Images(sent("look")));
    held.start(Typed::Invocation {
        input: sent("a skill"),
        line: "/skill demo".to_string(),
    });
    screen.saw_times("done", 2).await;
    // Refused on the switch under way, which they would cross; no turn runs.
    assert_eq!(screen.seen, [
        "start refused",
        "reply: An image goes with the next prompt; wait for the resume to end",
        "done",
        "start refused",
        "reply: `/skill` cannot run while the resume is under way",
        "done"
    ]);
    let invocation = format!("reply: {}", Request::Command("/skill demo").busy_refusal());
    go_on.send(()).expect("the session is stalled");
    let moved = screen.switch_ended().await;
    assert!(!held.switch_ended(moved));
    screen.saw_times("done", 3).await;

    // On the session moved to: a turn it opens itself takes the invocation's place.
    let go_on = held.session().stall_for_test();
    let left = left_elsewhere(held.session(), "waiting");
    held.start(Typed::Invocation {
        input: sent("a skill"),
        line: "/skill demo".to_string(),
    });
    go_on.send(()).expect("the session is stalled");
    within(left).await.expect("left");
    screen.saw(&invocation).await;
    screen.saw_times("done", 4).await;

    // Refused for another reason: the session is gone.
    within(held.session().release(Undelivered::Stay))
        .await
        .expect("let go");
    held.start(words("anyone?"));
    screen
        .saw(&format!("error: {}", MekaError::SessionClosed))
        .await;
    screen.saw_times("done", 5).await;
}

/// A task of the holder's that panics still says it is done, so the screen is not left busy.
#[tokio::test(start_paused = true)]
async fn a_command_whose_task_panics_is_still_done() {
    fn broken() -> Vec<Posted> {
        panic!("the command broke");
    }
    let fixture = Fixture::new(Vec::new(), true).await;
    let (held, mut screen) = fixture.hold(None).await;
    held.answer(async { broken() });
    screen.saw("done").await;
}

/// An answer to a prompt that is no longer open says, above the composer, that the question had
/// closed, whatever closed it, and nothing says the answer was given.
#[tokio::test(start_paused = true)]
async fn an_answer_to_a_prompt_gone_says_the_question_had_closed() {
    let fixture = Fixture::new(Vec::new(), true).await;
    let (held, mut screen) = fixture.hold(None).await;
    held.answer_prompt(
        PromptId(Uuid::new_v4()),
        Answer::Approval(meka_runtime::event::ApprovalAnswer::Allow),
        None,
        Some(Item::note("Allowed file_write")),
    );
    screen.saw("hint: The question had already closed").await;
    assert!(
        !screen.seen.iter().any(|seen| seen.contains("Allowed")),
        "{:#?}",
        screen.seen
    );
}

/// The screen attaches as the person at the terminal: one who misses nothing of what the session
/// tells, answers approvals and lets none expire, is shown both kinds of elicitation and the
/// reasoning as it streams, and keeps the session loaded while it holds it.
#[test]
fn the_screen_attaches_as_a_person_who_misses_nothing() {
    let observer = the_screen();
    assert!(observer.misses_nothing);
    assert!(observer.keeps_loaded);
    assert!(observer.shows_reasoning);
    assert_eq!(observer.attends, Some(None));
    assert_eq!(observer.elicits, Some(ElicitationKinds::BOTH));
    assert!(!observer.holds_no_turn);
}

/// What a command answers is posted ahead of its `Done`, in its order: the screen is busy with the
/// command until it has taken all of it, so a command typed behind it is served behind it.
#[tokio::test(start_paused = true)]
async fn a_command_s_answer_comes_ahead_of_its_done() {
    let fixture = Fixture::new(Vec::new(), true).await;
    let (held, mut screen) = fixture.hold(None).await;
    held.answer(async {
        vec![
            Posted::Reply("one".to_string()),
            Posted::Reply("two".to_string()),
        ]
    });
    screen.saw("done").await;
    assert_eq!(screen.seen, ["reply: one", "reply: two", "done"]);
}

/// A prompt a stop withdraws is answered the safe way, and one already gone meanwhile is said
/// nothing of: the person never answered it.
#[tokio::test(start_paused = true)]
async fn a_withdrawn_prompt_that_is_already_gone_says_nothing() {
    let fixture = Fixture::new(Vec::new(), true).await;
    let (held, mut screen) = fixture.hold(None).await;
    held.withdraw_prompt(
        PromptId(Uuid::new_v4()),
        Answer::Approval(meka_runtime::event::ApprovalAnswer::Deny),
    );
    // Asked behind the withdrawal, so what the withdrawal posts comes ahead of it.
    held.answer(async { vec![Posted::Reply("after".to_string())] });
    screen.saw("done").await;
    assert_eq!(screen.seen, ["reply: after", "done"]);
}

/// A link an answer opens is opened once the session has taken the answer, and not before: an
/// answer the session has not served opens nothing, and one to a prompt gone opens nothing ever.
#[tokio::test(start_paused = true)]
async fn an_answer_opens_its_link_once_the_session_has_taken_it() {
    let fixture = Fixture::new(
        vec![
            tool_round(vec![call(
                "w1",
                "file_write",
                serde_json::json!({"path": "noted.txt", "content": "noted"}),
            )]),
            text_round("Written."),
        ],
        true,
    )
    .await;
    let first = fixture.stored().await;
    let (mut held, mut screen) = fixture.hold(Some(first)).await;
    let opened = Arc::new(Mutex::new(Vec::new()));
    held.opening_links_with_for_test({
        let opened = Arc::clone(&opened);
        Arc::new(move |link| meka_base::sync::lock(&opened).push(link))
    });
    within(
        held.session()
            .set(meka_runtime::handle::SettingChange::Approvals(true)),
    )
    .await
    .expect("approvals on");
    held.answer_prompt(
        PromptId(Uuid::new_v4()),
        Answer::Approval(meka_runtime::event::ApprovalAnswer::Allow),
        Some("https://example.test/gone".to_string()),
        None,
    );
    held.start(words("write it"));
    let asked = screen
        .until(|posted| {
            matches!(posted, Posted::Read { read: Read::Event(event), .. }
                if matches!(&**event, Event::Prompt(PromptEvent::Opened(_))))
        })
        .await;
    let Posted::Read {
        read: Read::Event(event),
        ..
    } = asked
    else {
        unreachable!("until hands back what it waited for");
    };
    let Event::Prompt(PromptEvent::Opened(prompt)) = &*event else {
        unreachable!("until hands back what it waited for");
    };
    let go_on = held.session().stall_for_test();
    held.answer_prompt(
        prompt.id,
        Answer::Approval(meka_runtime::event::ApprovalAnswer::Allow),
        Some("https://example.test/login".to_string()),
        None,
    );
    for _ in 0..64 {
        tokio::task::yield_now().await;
    }
    assert!(
        meka_base::sync::lock(&opened).is_empty(),
        "nothing is opened before the session takes the answer"
    );
    go_on.send(()).expect("the session is stalled");
    screen.saw("0: ended Succeeded").await;
    assert_eq!(*meka_base::sync::lock(&opened), [
        "https://example.test/login".to_string()
    ]);
}

/// The row that says what an answer was is posted once the session has taken the answer, and not
/// before.
#[tokio::test(start_paused = true)]
async fn an_answer_s_row_is_posted_once_the_session_has_taken_it() {
    let fixture = Fixture::new(
        vec![
            tool_round(vec![call(
                "w1",
                "file_write",
                serde_json::json!({"path": "noted.txt", "content": "noted"}),
            )]),
            text_round("Written."),
        ],
        true,
    )
    .await;
    let first = fixture.stored().await;
    let (mut held, mut screen) = fixture.hold(Some(first)).await;
    within(
        held.session()
            .set(meka_runtime::handle::SettingChange::Approvals(true)),
    )
    .await
    .expect("approvals on");
    held.start(words("write it"));
    let asked = screen
        .until(|posted| {
            matches!(posted, Posted::Read { read: Read::Event(event), .. }
                if matches!(&**event, Event::Prompt(PromptEvent::Opened(_))))
        })
        .await;
    let Posted::Read {
        read: Read::Event(event),
        ..
    } = asked
    else {
        unreachable!("until hands back what it waited for");
    };
    let Event::Prompt(PromptEvent::Opened(prompt)) = &*event else {
        unreachable!("until hands back what it waited for");
    };
    let go_on = held.session().stall_for_test();
    held.answer_prompt(
        prompt.id,
        Answer::Approval(meka_runtime::event::ApprovalAnswer::Allow),
        None,
        Some(Item::note("Allowed file_write")),
    );
    screen.read_what_was_posted();
    assert!(
        !screen.seen.iter().any(|seen| seen.contains("Allowed")),
        "{:#?}",
        screen.seen
    );
    go_on.send(()).expect("the session is stalled");
    screen.saw("notice: Allowed file_write").await;
    // The write creates its directory, so the turn is read to its end: left under way, it creates
    // the fixture's directory again behind the fixture that removed it.
    screen.saw("0: ended Succeeded").await;
}

// Presses, stops and wakes.

/// The ladder climbs on what the stop found, which is the session's answer: a press that reaches a
/// turn the session opened itself, which neither the screen nor what the session showed knew of
/// yet, stops it as the first rung, and the press after that turn has ended starts a ladder of its
/// own.
#[tokio::test(start_paused = true)]
async fn the_ladder_climbs_on_what_the_stop_found() {
    let gate = CancellationToken::new();
    let fixture = Fixture::new(vec![held_reply(&gate)], true).await;
    let first = fixture.stored().await;
    let (mut held, mut screen) = fixture.hold(Some(first)).await;
    let go_on = held.session().stall_for_test();
    let left = left_elsewhere(held.session(), "go");
    held.press();
    go_on.send(()).expect("the session is stalled");
    within(left).await.expect("left");
    let found = screen.stopped().await;
    assert!(found.is_some(), "{:#?}", screen.seen);
    assert_eq!(held.stopped(found), Some(Escalation::CancelTurn));
    screen.saw("0: ended Canceled").await;
    assert_eq!(
        press(&mut held, &mut screen).await,
        Escalation::CancelTurn,
        "{:#?}",
        screen.seen
    );
}

/// A press is answered off the screen's task: one whose stop is held behind a stalled session
/// returns at once, says nothing until the stall ends, and climbs then on what the stop found.
#[tokio::test(start_paused = true)]
async fn a_press_whose_stop_is_held_returns_at_once_and_climbs_once_it_is_answered() {
    let gate = CancellationToken::new();
    let fixture = Fixture::new(vec![held_reply(&gate)], true).await;
    let first = fixture.stored().await;
    let (mut held, mut screen) = fixture.hold(Some(first)).await;
    held.start(words("go"));
    let turn = screen.admitted().await;
    let go_on = held.session().stall_for_test();
    held.press();
    screen.read_what_was_posted();
    assert!(
        !screen.seen.iter().any(|seen| seen.starts_with("stopped")),
        "{:#?}",
        screen.seen
    );
    go_on.send(()).expect("the session is stalled");
    let found = screen.stopped().await;
    assert_eq!(found, Some(turn));
    assert_eq!(held.stopped(found), Some(Escalation::CancelTurn));
}

/// The count starts over at each turn's start: a press in each of two turns in a row is the first
/// rung both times, and so is an idle press after a turn that started and ended since the last,
/// known only by the start the holder's reader read.
#[tokio::test(start_paused = true)]
async fn the_ladder_starts_over_with_each_turn_the_holder_reads() {
    let (one, two) = (CancellationToken::new(), CancellationToken::new());
    let rounds = vec![held_reply(&one), held_reply(&two), text_round("Done.")];
    let fixture = Fixture::new(rounds, true).await;
    let first = fixture.stored().await;
    let (mut held, mut screen) = fixture.hold(Some(first)).await;
    for turn in 1..=2 {
        held.start(words("go"));
        screen.admitted().await;
        within(fixture.provider.streams_reach(turn)).await;
        assert_eq!(
            press(&mut held, &mut screen).await,
            Escalation::CancelTurn,
            "turn {turn}"
        );
        screen.saw_times("0: ended Canceled", turn).await;
    }
    assert_eq!(press(&mut held, &mut screen).await, Escalation::CancelTurn);
    held.start(words("and done"));
    screen.saw("0: ended Succeeded").await;
    assert_eq!(
        press(&mut held, &mut screen).await,
        Escalation::CancelTurn,
        "the turn between the two idle presses started the count over"
    );
}

/// The second press in a turn stops every background task and says how many.
#[tokio::test(start_paused = true)]
async fn the_second_press_stops_the_tasks_and_says_so() {
    let gate = CancellationToken::new();
    let fixture = Fixture::new(building_then(unwinding()), true).await;
    let first = fixture.stored().await;
    let (mut held, mut screen) = fixture.hold(Some(first)).await;
    let _gate = gate;
    held.start(words("build"));
    within(fixture.build.reached.notified()).await;
    within(fixture.provider.streams_reach(2)).await;
    assert_eq!(press(&mut held, &mut screen).await, Escalation::CancelTurn);
    assert_eq!(
        press(&mut held, &mut screen).await,
        Escalation::CancelBackgroundTasks
    );
    screen.saw("notice: Stopping 1 background task").await;
    within(fixture.build.stopped.notified()).await;
}

/// A followup the screen left during a turn the person then stopped opens a turn at once, as one
/// typed after the turn would, though the screen sends no wake: the session opens what waits after
/// a stop on its own.
#[tokio::test(start_paused = true)]
async fn a_followup_left_during_a_stopped_turn_opens_a_turn_at_once() {
    let gate = CancellationToken::new();
    let fixture = Fixture::new(vec![held_reply(&gate), text_round("Followed.")], true).await;
    let first = fixture.stored().await;
    let (mut held, mut screen) = fixture.hold(Some(first)).await;
    held.start(words("go"));
    within(fixture.provider.streams_reach(1)).await;
    held.enqueue(InboxClass::Followup, "and then".to_string());
    screen.saw("queued").await;
    let pressed = Instant::now();
    press(&mut held, &mut screen).await;
    screen.saw("0: ended Canceled").await;
    screen.saw("0: ended Succeeded").await;
    assert_eq!(pressed.elapsed(), Duration::ZERO, "{:#?}", screen.seen);
    assert!(fixture.request(1).contains("and then"));
}

/// What else waits after a turn the person stopped, a steer that turn never read, opens a turn at
/// once too, not at the runtime's next pass over the store.
#[tokio::test(start_paused = true)]
async fn a_steer_left_during_a_stopped_turn_opens_a_turn_at_once() {
    let gate = CancellationToken::new();
    let fixture = Fixture::new(vec![held_reply(&gate), text_round("Steered.")], true).await;
    let first = fixture.stored().await;
    let (mut held, mut screen) = fixture.hold(Some(first)).await;
    held.start(words("go"));
    within(fixture.provider.streams_reach(1)).await;
    held.enqueue(InboxClass::Steer, "and this".to_string());
    screen.saw("queued").await;
    let pressed = Instant::now();
    press(&mut held, &mut screen).await;
    screen.saw("0: ended Canceled").await;
    screen.saw("0: ended Succeeded").await;
    assert_eq!(pressed.elapsed(), Duration::ZERO, "{:#?}", screen.seen);
    assert!(fixture.request(1).contains("and this"));
}

/// A stopped turn that left background work running says so, under the generation of the session
/// it was read from.
#[tokio::test(start_paused = true)]
async fn a_stopped_turn_says_what_it_left_running() {
    let gate = CancellationToken::new();
    let fixture = Fixture::new(building_then(held_reply(&gate)), true).await;
    let first = fixture.stored().await;
    let (mut held, mut screen) = fixture.hold(Some(first)).await;
    held.start(words("build"));
    within(fixture.build.reached.notified()).await;
    within(fixture.provider.streams_reach(2)).await;
    press(&mut held, &mut screen).await;
    let ended = screen.saw("0: ended Canceled").await;
    let said = screen
        .saw("0: note: 1 background task(s) still running; stop them with `/task cancel --all`")
        .await;
    assert!(ended < said, "{:#?}", screen.seen);
}

// The way out.

/// The way out says its lines in their order, and leaves where it stands at the bound a
/// signal set, past a turn that does not heed its stop.
#[tokio::test(start_paused = true)]
async fn the_way_out_says_its_lines_and_stays_within_its_bound() {
    let fixture = Fixture::new(building_then(unwinding()), true).await;
    let first = fixture.stored().await;
    let (mut held, _screen) = fixture.hold(Some(first)).await;
    held.start(words("build"));
    within(fixture.build.reached.notified()).await;
    within(fixture.provider.streams_reach(2)).await;
    let signaled = Instant::now();
    held.hear(Interruption::Signal);
    let (_send, mut interruptions) = Interruptions::for_test();
    let (left, printed) = within(meka_base::streams::capture_for_test(
        held.leave(&mut interruptions),
    ))
    .await;
    assert_eq!(signaled.elapsed(), SIGNALED_EXIT_BOUND);
    assert!(left.now);
    assert!(interrupted(&left), "{:?}", left.result);
    let leaving = printed
        .find(&format!("Leaving session: {first}"))
        .expect("the session is named");
    let stopping = printed
        .find("Stopping 1 background task")
        .expect("the task is counted");
    assert!(leaving < stopping, "{printed}");
}

/// The way out hears what reaches the process: past a turn that ignores its stop, with no bound
/// set, three presses end it at the drain's grace from the third, as an interrupted run that leaves
/// where it stands, and a signal heard after them does not move the bound later.
#[tokio::test(start_paused = true)]
async fn the_way_out_hears_three_presses_and_leaves_at_the_drain_s_grace() {
    let fixture = Fixture::new(vec![unwinding()], true).await;
    let first = fixture.stored().await;
    let (mut held, mut screen) = fixture.hold(Some(first)).await;
    held.start(words("go"));
    screen.admitted().await;
    within(fixture.provider.streams_reach(1)).await;
    let (send, mut interruptions) = Interruptions::for_test();
    for heard in [
        Interruption::Press,
        Interruption::Press,
        Interruption::Press,
        Interruption::Signal,
    ] {
        send.send(heard).expect("the way out listens");
    }
    let pressed = Instant::now();
    let left = within(held.leave(&mut interruptions)).await;
    assert_eq!(pressed.elapsed(), INTERRUPT_DRAIN_GRACE);
    assert!(left.now);
    assert!(interrupted(&left), "{:?}", left.result);
}

/// The way out never waits on the session's answer: past a session stuck in a call, a signal is
/// heard at once and bounds it.
#[tokio::test(start_paused = true)]
async fn a_signal_bounds_the_way_out_of_a_session_stuck_in_a_call() {
    let fixture = Fixture::new(vec![unwinding()], true).await;
    let first = fixture.stored().await;
    let (mut held, mut screen) = fixture.hold(Some(first)).await;
    held.start(words("go"));
    screen.admitted().await;
    within(fixture.provider.streams_reach(1)).await;
    let go_on = held.session().stall_for_test();
    let (send, mut interruptions) = Interruptions::for_test();
    send.send(Interruption::Signal)
        .expect("the way out listens");
    let signaled = Instant::now();
    let left = within(held.leave(&mut interruptions)).await;
    drop(go_on);
    assert_eq!(signaled.elapsed(), SIGNALED_EXIT_BOUND);
    assert!(left.now);
    assert!(interrupted(&left), "{:?}", left.result);
}

/// Past a session stuck in a call, three presses heard on the way out end it at the drain's grace
/// from the third: no press waits on the session's answer to the one before it.
#[tokio::test(start_paused = true)]
async fn three_presses_end_the_way_out_of_a_session_stuck_in_a_call() {
    let fixture = Fixture::new(vec![unwinding()], true).await;
    let first = fixture.stored().await;
    let (mut held, mut screen) = fixture.hold(Some(first)).await;
    held.start(words("go"));
    screen.admitted().await;
    within(fixture.provider.streams_reach(1)).await;
    let go_on = held.session().stall_for_test();
    let (send, mut interruptions) = Interruptions::for_test();
    for _ in 0..3 {
        send.send(Interruption::Press).expect("the way out listens");
    }
    let pressed = Instant::now();
    let left = within(held.leave(&mut interruptions)).await;
    drop(go_on);
    assert_eq!(pressed.elapsed(), INTERRUPT_DRAIN_GRACE);
    assert!(left.now);
    assert!(interrupted(&left), "{:?}", left.result);
}

/// The screen's presses climb whether or not the session answers: past a session stuck in a call,
/// the second stops the background tasks and the third leaves, each at once.
#[tokio::test(start_paused = true)]
async fn presses_on_a_session_stuck_in_a_call_climb_at_once() {
    let fixture = Fixture::new(vec![unwinding()], true).await;
    let first = fixture.stored().await;
    let (mut held, mut screen) = fixture.hold(Some(first)).await;
    held.start(words("go"));
    screen.admitted().await;
    within(fixture.provider.streams_reach(1)).await;
    let go_on = held.session().stall_for_test();
    assert_eq!(held.press(), Vec::new(), "the first waits on its answer");
    assert_eq!(held.press(), [
        Escalation::CancelTurn,
        Escalation::CancelBackgroundTasks
    ]);
    assert_eq!(held.press(), [Escalation::Leave]);
    drop(go_on);
}

/// The way out answers as it was told to leave: interrupted and ended within its bound, as an
/// interrupted run that is shut down first; asked, as one that ended well.
#[tokio::test(start_paused = true)]
async fn the_way_out_answers_as_it_was_told_to_leave() {
    let fixture = Fixture::new(Vec::new(), true).await;
    let (held, _screen) = fixture.hold(None).await;
    let (send, mut interruptions) = Interruptions::for_test();
    for _ in 0..3 {
        send.send(Interruption::Press).expect("the way out listens");
    }
    let left = within(held.leave(&mut interruptions)).await;
    assert!(!left.now);
    assert!(interrupted(&left), "{:?}", left.result);

    let fixture = Fixture::new(Vec::new(), true).await;
    let (held, _screen) = fixture.hold(None).await;
    let (_send, mut interruptions) = Interruptions::for_test();
    let left = within(held.leave(&mut interruptions)).await;
    assert!(!left.now);
    assert!(left.result.is_ok(), "{:?}", left.result);
}

/// The way out past a background run that ignores its stop ends at the runs' grace, saying so.
#[tokio::test(start_paused = true)]
async fn the_way_out_past_a_run_that_ignores_its_stop_ends_at_the_runs_grace() {
    let fixture = Fixture::new(building_then(text_round("Started.")), false).await;
    let first = fixture.stored().await;
    let (mut held, mut screen) = fixture.hold(Some(first)).await;
    held.start(words("build"));
    screen.saw("0: ended Succeeded").await;
    let logs = meka_base::streams::capture::capture_logs(tracing::Level::WARN);
    let (_send, mut interruptions) = Interruptions::for_test();
    let leaving = Instant::now();
    let left = within(held.leave(&mut interruptions)).await;
    assert!(leaving.elapsed() >= BACKGROUND_EXIT_GRACE);
    assert!(left.result.is_ok(), "{:?}", left.result);
    assert!(
        logs.logged().contains(
            "background task(s) still running after 5s; leaving them to the next session open"
        ),
        "{}",
        logs.logged()
    );
}

fn interrupted(left: &Leaving) -> bool {
    left.result.as_ref().is_err_and(|error| {
        matches!(
            error.downcast_ref::<MekaError>(),
            Some(MekaError::Interrupted)
        )
    })
}

// The opening.

/// The workspace directories this run adds reach the session the screen opens, a new one and a
/// stored one.
#[tokio::test(start_paused = true)]
async fn the_workspace_directories_a_run_adds_reach_the_session_it_opens() {
    let fixture = Fixture::new(Vec::new(), true).await;
    let first = fixture.stored().await;
    let root = fixture.root.path().join("added");
    let overrides = || meka_base::config::CliOverrides {
        additional_workspace_directories: vec![root.clone()],
        ..meka_base::config::CliOverrides::default()
    };
    for resume in [None, Some(first)] {
        let mut asked = fixture.asked_with(overrides());
        asked.resume = resume.map(|id| SessionResume::Id(id.to_string()));
        let (_, snapshot) = fixture.hold_as(asked).await;
        assert_eq!(
            snapshot.session.settings.roots,
            std::slice::from_ref(&root),
            "{resume:?}"
        );
    }
}

/// The launch sweeps what has expired once the session it opens is held, which its lock spares.
#[tokio::test(start_paused = true)]
async fn the_launch_sweeps_what_has_expired_and_spares_the_session_it_opens() {
    let fixture = Fixture::with(Vec::new(), true, "\n[session]\nretention = \"30d\"\n").await;
    let (expired, opened) = (fixture.stored().await, fixture.stored().await);
    let store = fixture.store();
    let long_ago = "2029-11-01T00:00:00+00:00";
    for session in [expired, opened] {
        within(store.set_session_updated_at_for_test(session, long_ago))
            .await
            .expect("aged");
    }
    fixture.hold(Some(opened)).await;
    let left = within(store.all_session_ids())
        .await
        .expect("the sessions read");
    assert_eq!(left, [opened.to_string()]);
}

// The screen's wording of the runtime's refusals.

#[test]
fn a_command_refused_while_a_turn_runs_is_worded_as_the_busy_refusal() {
    assert_eq!(
        refusal_of(Request::Command("/cd there"), &MekaError::TurnInFlight {
            doing: "move"
        }),
        Some(Request::Command("/cd there").busy_refusal())
    );
}

#[test]
fn a_session_with_no_row_yet_is_no_active_session() {
    assert_eq!(
        refusal(&MekaError::SessionNotStored).as_deref(),
        Some("No active session yet")
    );
}

#[test]
fn a_schedule_not_found_is_worded_as_the_show_door_words_it() {
    assert_eq!(
        refusal(&MekaError::ScheduleNotFound { id: "abc".into() }).as_deref(),
        Some("No schedule matching 'abc'")
    );
}

/// A task no prefix names is worded as the task doors the screen called word it.
#[test]
fn a_task_not_found_is_worded_as_the_task_doors_word_it() {
    assert_eq!(
        refusal(&MekaError::TaskNotFound {
            task: "zzzzzzzz".into()
        })
        .as_deref(),
        Some("No background task matching 'zzzzzzzz'")
    );
}

#[test]
fn a_memory_not_found_is_worded_as_the_show_door_words_it() {
    assert_eq!(
        refusal(&MekaError::MemoryNotFound {
            name: "gone".into()
        }),
        Some("no memory named 'gone'".to_string())
    );
}

#[test]
fn an_mcp_server_with_none_configured_is_no_mcp_servers() {
    let none = MekaError::UnknownMcpServer {
        name: "x".into(),
        known: Vec::new(),
    };
    assert_eq!(refusal(&none).as_deref(), Some("No MCP servers"));
    let some = MekaError::UnknownMcpServer {
        name: "x".into(),
        known: vec!["a".into()],
    };
    assert_eq!(
        refusal(&some),
        Some(meka_base::text::unknown_name("MCP server", "x", ["a"]))
    );
}

/// The refusal while sub-agents run says what they hold up: a switch of session, or the removal
/// of the session held.
#[test]
fn sub_agents_at_work_refuse_a_switch_by_what_it_is() {
    assert_eq!(
        subagents_still_running(2, SwitchTo::Fork),
        "2 sub-agent(s) still running; press Ctrl+C twice to stop them before switching sessions"
    );
    assert_eq!(
        subagents_still_running(1, SwitchTo::Remove),
        "1 sub-agent(s) still running; press Ctrl+C twice to stop them before removing the active \
         session"
    );
}

#[test]
fn a_refusal_while_leaving_says_nothing() {
    assert_eq!(refusal(&MekaError::Leaving), None);
}

#[test]
fn any_other_refusal_says_its_own_sentence() {
    let id = Uuid::new_v4();
    assert_eq!(
        refusal(&MekaError::SessionNotFound(id)),
        Some(MekaError::SessionNotFound(id).to_string())
    );
}
