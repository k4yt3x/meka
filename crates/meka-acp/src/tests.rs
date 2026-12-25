//! The translation against scripted turns of a real runtime over a temporary installation: each
//! turn's events drawn live, then the session's history read back and drawn as a replay, the two
//! held to each other but for what only one of them says. Every test paces itself on an event of
//! the session's; a wait a deadlock would make endless is bounded by [`within`], whose timer a
//! paused clock reaches only once nothing at all can run.

use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex},
    time::Duration,
};

use meka_agent::testing::{call, tool_round};
use meka_base::{
    config::{CliOverrides, Environment, ResolvedConfig},
    conversation::PromptRetention,
    error::Result,
    permission::Permission,
};
use meka_provider::mock::{MockEvent, MockProvider, MockStopReason, text_round};
use meka_runtime::{
    event::{Event, RowPosition, SessionSettings, Snapshot},
    handle::{NewInboxItem, NewTurn, SettingChange, TurnInput, TurnOrigin},
    observer::{Observer, Subscription},
    process::{NewSession, Opened, RuntimeSettings, RuntimeSetup, Serves, WriteRow},
    prompt::ClientAnswers,
};
use tokio::sync::Notify;
use uuid::Uuid;

use super::{
    sessions::{REPLAY_PAGE_ENTRIES, ReplayPages},
    updates::{Said, TurnAnswer, Updates},
    *,
};
use crate::{cards::EditorThread, client::SharedClientState};

/// The installation every test's runtime serves: two profiles, every level, background work.
const CONFIG: &str = "default_profile = \"mock\"\n\n[accounts.mock]\nbackend = \
                      \"openai-chat-completions\"\nbase_url = \"http://127.0.0.1:9/\"\n\n\
                      [profiles.mock]\naccount = \"mock\"\nmodel = \"mock-model\"\n\n\
                      [profiles.other]\naccount = \"mock\"\nmodel = \"other-model\"\n\n\
                      [permissions]\ndefault = \"read\"\nenabled = [\"read\", \"workspace\", \
                      \"unrestricted\"]\n\n[background]\nenabled = true\n";

/// `future`, which must end: under a paused clock the bound is reached only when nothing else can
/// run, which is a deadlock.
pub(super) async fn within<T>(future: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(3600), future)
        .await
        .expect("the session does not wait forever")
}

/// One scripted provider a session: the next given, for each session the factory is first asked
/// for, the parent's before its sub-agents'.
#[derive(Default)]
pub(super) struct Scripts {
    given: Mutex<VecDeque<Arc<MockProvider>>>,
    by_session: Mutex<HashMap<Option<Uuid>, Arc<MockProvider>>>,
}

impl Scripts {
    /// The script the next session opened runs.
    pub(super) fn give(&self, rounds: Vec<Vec<MockEvent>>) -> Arc<MockProvider> {
        let provider = Arc::new(MockProvider::from_rounds(rounds));
        meka_base::sync::lock(&self.given).push_back(Arc::clone(&provider));
        provider
    }

    fn factory(self: &Arc<Self>) -> meka_provider::ProviderFactory {
        let scripts = Arc::clone(self);
        Arc::new(move |session| {
            let next = || {
                meka_base::sync::lock(&scripts.given)
                    .pop_front()
                    .unwrap_or_else(|| Arc::new(MockProvider::from_rounds(Vec::new())))
            };
            // A session created is asked for before it has an id: each such is a session of
            // its own.
            let provider: Arc<dyn meka_provider::Provider> = match session {
                None => next(),
                Some(_) => meka_base::sync::lock(&scripts.by_session)
                    .entry(session)
                    .or_insert_with(next)
                    .clone(),
            };
            provider
        })
    }
}

/// A runtime over a temporary installation, holding the sessions its editor has open.
pub(super) struct Fixture {
    root: tempfile::TempDir,
    pub(super) runtime: Runtime,
    pub(super) scripts: Arc<Scripts>,
}

impl Fixture {
    /// A runtime whose sessions are given `tools` beside their own.
    pub(super) async fn new(tools: Vec<Arc<dyn meka_tools::Tool>>) -> Self {
        Self::releasing(tools, None).await
    }

    /// [`Self::new`], letting a session go `idle_release` after its last activity.
    pub(super) async fn releasing(
        tools: Vec<Arc<dyn meka_tools::Tool>>,
        idle_release: Option<Duration>,
    ) -> Self {
        let root = tempfile::tempdir().expect("a temporary directory");
        let config = root.path().join("config");
        std::fs::create_dir_all(&config).expect("the config directory");
        std::fs::create_dir_all(root.path().join("work")).expect("the working directory");
        std::fs::write(config.join("config.toml"), CONFIG).expect("config.toml");
        let directories =
            meka_base::paths::Directories::new(Some(config), Some(root.path().join("data")));
        let scripts = Arc::new(Scripts::default());
        let Opened { runtime, .. } = Runtime::open(RuntimeSetup {
            config: ResolvedConfig::resolve(
                CliOverrides::default(),
                &Environment::default(),
                &directories,
            ),
            clock: meka_base::clock::Clock::following_tokio_for_test(
                "2030-01-01T00:00:00Z".parse().expect("a time"),
            ),
            serves: Serves::Held,
            settings: RuntimeSettings {
                idle_release,
                delete_when_idle: false,
                max_concurrent_turns: None,
                inbox_retry_ceiling: Duration::from_secs(3600),
                reattach_grace: Duration::from_secs(30),
                shutdown_grace: Duration::from_secs(5),
                replay_events: 0,
                default_directory: None,
            },
            serving: None,
            item_error_text: None,
            item_reason_text: None,
            one_shot: false,
            mcp_without_servers: false,
            providers: Some(scripts.factory()),
            tools,
        })
        .await
        .expect("the runtime opens");
        Self {
            root,
            runtime,
            scripts,
        }
    }

    pub(super) fn work(&self) -> std::path::PathBuf {
        self.root.path().join("work")
    }

    /// The installation's own directories, which the runtime was opened over.
    pub(super) fn directories(&self) -> meka_base::paths::Directories {
        meka_base::paths::Directories::new(
            Some(self.root.path().join("config")),
            Some(self.root.path().join("data")),
        )
    }

    /// A session at `level` whose turns run `rounds`, its row written as an editor's is.
    pub(super) async fn session(
        &self,
        level: Permission,
        rounds: Vec<Vec<MockEvent>>,
    ) -> SessionHandle {
        self.scripts.give(rounds);
        self.create(level).await
    }

    /// A session at `level` whose turns run the script given last, its row written as an
    /// editor's is.
    pub(super) async fn create(&self, level: Permission) -> SessionHandle {
        within(self.runtime.create(NewSession {
            level,
            approvals: true,
            profile: None,
            project: None,
            directory: self.work(),
            roots: Vec::new(),
            run_roots: Vec::new(),
            readable_roots: Vec::new(),
            answers: ClientAnswers {
                approvals: true,
                elicitations: true,
                on_return: false,
                shows_reasoning: true,
            },
            write_row: WriteRow::Now,
            token_id: None,
        }))
        .await
        .expect("the session is created")
    }
}

/// What an editor attaches with: it never falls behind, keeps the session loaded, is shown
/// reasoning, attends approvals and shows forms.
pub(super) fn editor() -> Observer {
    Observer {
        misses_nothing: true,
        keeps_loaded: true,
        shows_reasoning: true,
        attends: Some(Some(meka_base::ports::APPROVAL_TIMEOUT)),
        elicits: Some(meka_runtime::observer::ElicitationKinds {
            form: true,
            url: false,
        }),
        ..Observer::default()
    }
}

/// A session's events as its reader takes them, through the translator.
pub(super) struct Reader {
    pub(super) subscription: Subscription,
    pub(super) updates: Updates,
    pub(super) snapshot: Snapshot,
    /// What the translator gave, in order.
    pub(super) said: Vec<Said>,
}

impl Reader {
    /// The reader of `session` attached as `observer`, whose client advertised `client`.
    pub(super) async fn attach(
        session: &SessionHandle,
        observer: Observer,
        client: SharedClientState,
    ) -> Self {
        Self::attach_relaying(session, observer, client, false).await
    }

    /// [`Self::attach`], a provider's own words relayed to the editor when `relay` says so.
    pub(super) async fn attach_relaying(
        session: &SessionHandle,
        observer: Observer,
        client: SharedClientState,
        relay: bool,
    ) -> Self {
        let mut subscription = within(session.attach(observer)).await.expect("attached");
        let attached = within(subscription.next()).await.expect("its snapshot");
        let Event::Attached(snapshot) = &*attached.event else {
            panic!("the first event is the snapshot: {attached:?}");
        };
        let snapshot = Snapshot::clone(snapshot);
        let mut updates = Updates::new(&snapshot, EditorThread::Empty, client, relay);
        let said = updates.in_flight();
        Self {
            subscription,
            updates,
            snapshot,
            said,
        }
    }

    /// The next event, drawn; none once the session has closed.
    pub(super) async fn read(&mut self) -> Option<Arc<Event>> {
        let published = within(self.subscription.next()).await?;
        let said = self.updates.take(&published.event);
        self.said.extend(said);
        Some(published.event)
    }

    /// Read until a turn's end has been drawn, and give what it answers.
    pub(super) async fn until_ended(&mut self) -> &TurnAnswer {
        let from = self.said.len();
        let at = loop {
            self.read().await.expect("the session goes on");
            if let Some(at) = self.said[from..]
                .iter()
                .position(|said| matches!(said, Said::Ended(_)))
            {
                break from + at;
            }
        };
        let Said::Ended(answer) = &self.said[at] else {
            unreachable!("found as a turn's end")
        };
        answer
    }
}

/// A person's prompt of `words`.
pub(super) fn says(words: &str) -> NewTurn {
    NewTurn {
        input: TurnInput::words(words.to_string(), Vec::new()).expect("words"),
        origin: TurnOrigin::Person,
        if_unanswered: PromptRetention::Keep,
        held: true,
    }
}

/// What `said` tells the editor, a line an update, the chunks of one message joined: a
/// transcript to compare, with the fields each kind is read by.
pub(super) fn lines(said: &[Said]) -> Vec<String> {
    joined(said.iter())
}

/// What a replay draws of a live run: the thread's lines of what was said, with the gauge, the
/// plan, the settings and the turn's end left out before chunks are joined.
fn thread_of(said: &[Said]) -> Vec<String> {
    joined(said.iter().filter(|said| {
        let line = said_line(said);
        ["says ", "thinks ", "user ", "card ", "update ", "notice "]
            .iter()
            .any(|kind| line.starts_with(kind))
    }))
}

/// The chunks in `said`, each by its kind as [`lines`] names it and the `messageId` it carries.
pub(super) fn message_ids(said: &[Said]) -> Vec<(&'static str, Option<String>)> {
    said.iter()
        .filter_map(|said| {
            let line = said_line(said);
            let kind = ["says", "thinks", "user", "notice"]
                .into_iter()
                .find(|kind| {
                    line.strip_prefix(kind)
                        .is_some_and(|rest| rest.starts_with(' '))
                })?;
            Some((kind, message_id(said)))
        })
        .collect()
}

/// The `messageId` the chunk `said` carries.
fn message_id(said: &Said) -> Option<String> {
    let Said::Update(update) = said else {
        return None;
    };
    serde_json::to_value(update).expect("serializes")["messageId"]
        .as_str()
        .map(str::to_string)
}

/// One thing said as a line of [`lines`].
fn said_line(said: &Said) -> String {
    match said {
        Said::Update(update) => update_line(update),
        Said::Options(settings) => format!("options {}", settings.level),
        Said::Ask(ask) => match &ask.card {
            Some((card, _)) => format!("ask {card}"),
            None => "ask elicitation".to_string(),
        },
        Said::Closed { expired, .. } => format!("closed expired={expired}"),
        Said::Ended(ended) => match &ended.answer {
            Ok(response) => format!(
                "ended {}",
                serde_json::to_value(response).expect("serializes")["stopReason"]
                    .as_str()
                    .unwrap_or_default()
            ),
            Err(error) => format!("ended error {error}"),
        },
    }
}

/// `said`, a reply's words and its thoughts each joined into one line as an editor that reads
/// `messageId` joins them: a chunk goes with the chunk of its kind before it, unless each carries
/// an id and the two differ.
fn joined<'a>(said: impl Iterator<Item = &'a Said>) -> Vec<String> {
    let mut lines: Vec<(String, Option<String>)> = Vec::new();
    for said in said {
        let line = said_line(said);
        let id = message_id(said);
        let joined = ["says ", "thinks "]
            .into_iter()
            .find(|kind| line.starts_with(kind))
            .and_then(|kind| {
                let (last, held) = lines.last_mut()?;
                let apart = matches!((&*held, &id), (Some(held), Some(id)) if held != id);
                (last.starts_with(kind) && !apart).then_some((last, held, kind))
            });
        match joined {
            Some((last, held, kind)) => {
                last.push_str(&line[kind.len()..]);
                if held.is_none() {
                    *held = id;
                }
            }
            None => lines.push((line, id)),
        }
    }
    lines.into_iter().map(|(line, _)| line).collect()
}

/// One update as a line of [`lines`].
pub(super) fn update_line(update: &agent_client_protocol::v1::schema::SessionUpdate) -> String {
    let value = serde_json::to_value(update).expect("serializes");
    let field = |name: &str| value[name].as_str().unwrap_or("-").to_string();
    let text = |content: &serde_json::Value| match content["type"].as_str() {
        Some("text") => content["text"].as_str().unwrap_or_default().to_string(),
        Some("image") => format!("image {}", content["mimeType"].as_str().unwrap_or_default()),
        Some("resource_link") => format!("link {}", content["uri"].as_str().unwrap_or_default()),
        Some(other) => other.to_string(),
        None => String::new(),
    };
    let contents = || {
        value["content"]
            .as_array()
            .map(|blocks| {
                blocks
                    .iter()
                    .map(|block| match block["type"].as_str() {
                        Some("content") => text(&block["content"]),
                        Some(other) => other.to_string(),
                        None => String::new(),
                    })
                    .collect::<Vec<_>>()
                    .join(" | ")
            })
            .unwrap_or_default()
    };
    match value["sessionUpdate"].as_str().unwrap_or_default() {
        // A notice said as a chunk, for a client that renders none, is Meka's line of its own.
        "agent_message_chunk" if text(&value["content"]).starts_with("[Meka") => {
            format!("notice {}", text(&value["content"]))
        }
        "agent_message_chunk" => format!("says {}", text(&value["content"])),
        "agent_thought_chunk" => format!("thinks {}", text(&value["content"])),
        "user_message_chunk" => format!("user {}", text(&value["content"])),
        "tool_call" => format!(
            "card {} {} {}: {}",
            field("toolCallId"),
            field("status"),
            field("title"),
            contents()
        ),
        "tool_call_update" => format!(
            "update {} {}: {}",
            field("toolCallId"),
            field("status"),
            contents()
        ),
        "plan" => format!(
            "plan {}",
            value["entries"]
                .as_array()
                .map(Vec::len)
                .unwrap_or_default()
        ),
        "usage_update" => format!("usage {}/{}", value["used"], value["size"]),
        "current_mode_update" => format!("mode {}", field("currentModeId")),
        "session_info_update" => format!("title {}", field("title")),
        other => other.to_string(),
    }
}

/// The session's whole history read back, drawn as `session/load` replays it to an editor that
/// advertised `client`: a page at a time, then the replay's end.
pub(super) async fn replayed(
    runtime: &Runtime,
    snapshot: &Snapshot,
    client: SharedClientState,
) -> Vec<Said> {
    let mut updates = Updates::new(snapshot, EditorThread::Empty, client, false);
    let id = snapshot.session.id().expect("the session's row");
    let mut said = replayed_pages(runtime, id, RowPosition(i64::MAX), &mut updates).await;
    said.extend(updates.replay_ended());
    said
}

/// What `updates` says of the pages of the history of `session` up to `through`.
pub(super) async fn replayed_pages(
    runtime: &Runtime,
    session: Uuid,
    through: RowPosition,
    updates: &mut Updates,
) -> Vec<Said> {
    let mut pages = ReplayPages::new(runtime, session, through);
    let mut said = Vec::new();
    while let Some(page) = within(pages.next()).await.expect("the history reads") {
        said.extend(updates.replay(&page.entries, &pages.stored(&page)));
    }
    said
}

/// What a replay draws of a live transcript: what the editor's thread shows of the turn, without
/// the gauge, the plan, the settings and the turn's end, which a replay never says.
fn thread(lines: &[String]) -> Vec<String> {
    lines
        .iter()
        .filter(|line| {
            ["says ", "thinks ", "user ", "card ", "update "]
                .iter()
                .any(|kind| line.starts_with(kind))
        })
        .cloned()
        .collect()
}

/// A tool that answers `built`, once `go` lets it when it is given one.
pub(super) struct Build {
    pub(super) reached: Notify,
    pub(super) go: Option<Notify>,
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

    fn required_permission(&self) -> Permission {
        Permission::Read
    }

    async fn execute(
        &self,
        _input: serde_json::Value,
        _context: meka_tools::ToolContext,
    ) -> Result<meka_tools::ToolOutput> {
        self.reached.notify_one();
        if let Some(go) = &self.go {
            go.notified().await;
        }
        Ok(meka_tools::ToolOutput::text("built".to_string(), false))
    }
}

pub(super) fn build(go: bool) -> Arc<Build> {
    Arc::new(Build {
        reached: Notify::new(),
        go: go.then(Notify::new),
    })
}

/// A reply's words reach the editor as they stream, and the title the session derives from the
/// prompt meanwhile is held to the turn's end and said ahead of its answer, once, as
/// `acp_first_turn_emits_session_info_update_title` holds against the binary. A replay says the
/// prompt the editor typed, which the live run left to the editor's own thread.
#[tokio::test(start_paused = true)]
async fn a_reply_s_words_then_the_title_then_the_answer() {
    let fixture = Fixture::new(Vec::new()).await;
    let session = fixture
        .session(Permission::Read, vec![text_round("Hello there.")])
        .await;
    let mut reader = Reader::attach(&session, editor(), SharedClientState::default()).await;
    within(session.start(says("hi"))).await.expect("admitted");
    reader.until_ended().await;
    let live = lines(&reader.said);
    assert_eq!(live, [
        "says Hello there.",
        "usage 0/1000000",
        "title hi",
        "ended end_turn"
    ]);

    let stored = lines(
        &replayed(
            &fixture.runtime,
            &reader.snapshot,
            SharedClientState::default(),
        )
        .await,
    );
    let mut expected = vec!["user hi".to_string()];
    expected.extend(thread(&live));
    assert_eq!(stored, expected);
}

/// Thinking, a call and an answer: the thought as it streams, as
/// `acp_session_prompt_streams_a_thought_as_agent_thought_chunks` holds against the binary, the
/// call's card as its arguments are, its result closing it, then the answer; a replay draws the
/// same.
#[tokio::test(start_paused = true)]
async fn thinking_a_call_and_an_answer_are_drawn_alike_live_and_stored() {
    let fixture = Fixture::new(vec![build(false) as Arc<dyn meka_tools::Tool>]).await;
    let mut round = vec![
        MockEvent::ThinkingDelta {
            text: "Weighing it.".to_string(),
        },
        MockEvent::ThinkingComplete { opaque: None },
    ];
    round.extend(tool_round(vec![call("t1", "build", serde_json::json!({}))]));
    let session = fixture
        .session(Permission::Read, vec![round, text_round("Done.")])
        .await;
    let mut reader = Reader::attach(&session, editor(), SharedClientState::default()).await;
    within(session.start(says("go"))).await.expect("admitted");
    reader.until_ended().await;
    let live = thread(&lines(&reader.said));
    assert_eq!(live, [
        "thinks Weighing it.",
        "card t1 in_progress build: ",
        "update t1 completed: built",
        "says Done.",
    ]);
    let stored = lines(
        &replayed(
            &fixture.runtime,
            &reader.snapshot,
            SharedClientState::default(),
        )
        .await,
    );
    let mut expected = vec!["user go".to_string()];
    expected.extend(live);
    assert_eq!(stored, expected);
}

/// Each reply of a turn is one message to the editor, its thoughts and its words chunks of it and
/// the next reply's chunks another's, live as on a replay, where the prompt is one more and a
/// second replay tells each under the id the first did.
#[tokio::test(start_paused = true)]
async fn each_reply_of_a_turn_is_one_message_live_and_on_a_replay() {
    let fixture = Fixture::new(vec![build(false) as Arc<dyn meka_tools::Tool>]).await;
    let thought = |text: &str| {
        vec![
            MockEvent::ThinkingDelta {
                text: text.to_string(),
            },
            MockEvent::ThinkingComplete { opaque: None },
        ]
    };
    let mut first = thought("Weighing it.");
    first.push(MockEvent::Text {
        text: "Building.".to_string(),
    });
    first.extend(tool_round(vec![call("t1", "build", serde_json::json!({}))]));
    let mut second = thought("Checking.");
    second.extend(text_round("Done."));
    let session = fixture.session(Permission::Read, vec![first, second]).await;
    let mut reader = Reader::attach(&session, editor(), SharedClientState::default()).await;
    within(session.start(says("go"))).await.expect("admitted");
    reader.until_ended().await;
    // A message's chunks of one kind, however many its words came in.
    let messages = |said: &[Said]| {
        let mut chunks = message_ids(said);
        chunks.dedup();
        chunks
    };
    let live = messages(&reader.said);
    let [
        ("thinks", Some(weighing)),
        ("says", Some(building)),
        ("thinks", Some(checking)),
        ("says", Some(done)),
    ] = live.as_slice()
    else {
        panic!("{live:?}");
    };
    assert_eq!(weighing, building, "one reply, one message");
    assert_eq!(checking, done);
    assert_ne!(building, checking, "the next reply is another");

    let replay = async || {
        messages(
            &replayed(
                &fixture.runtime,
                &reader.snapshot,
                SharedClientState::default(),
            )
            .await,
        )
    };
    let stored = replay().await;
    let [
        ("user", Some(prompt)),
        ("thinks", Some(first_thought)),
        ("says", Some(first_words)),
        ("thinks", Some(second_thought)),
        ("says", Some(second_words)),
    ] = stored.as_slice()
    else {
        panic!("{stored:?}");
    };
    assert_eq!(first_thought, first_words);
    assert_eq!(second_thought, second_words);
    assert_ne!(prompt, first_words);
    assert_ne!(first_words, second_words);
    assert_eq!(replay().await, stored);
}

/// A call whose reply ends one page of a replay and whose result begins the next is drawn as the
/// live run drew it: its card opened and then completed, never closed between the two as a call no
/// result followed.
#[tokio::test(start_paused = true)]
async fn a_call_and_its_result_on_two_pages_of_a_replay_are_drawn_as_live() {
    let fixture = Fixture::new(vec![build(false) as Arc<dyn meka_tools::Tool>]).await;
    let session = fixture
        .session(Permission::Read, vec![
            tool_round(vec![call("t1", "build", serde_json::json!({}))]),
            text_round("One."),
            tool_round(vec![call("t2", "build", serde_json::json!({}))]),
            text_round("Two."),
        ])
        .await;
    let mut reader = Reader::attach(&session, editor(), SharedClientState::default()).await;
    for prompt in ["first", "second"] {
        within(session.start(says(prompt))).await.expect("admitted");
        reader.until_ended().await;
    }
    // Four rows a turn: its prompt, the reply that calls, the result, the answer. The second
    // turn's call is the sixth row.
    assert_eq!(6 % REPLAY_PAGE_ENTRIES, 0, "the call's reply ends a page");
    let stored = lines(
        &replayed(
            &fixture.runtime,
            &reader.snapshot,
            SharedClientState::default(),
        )
        .await,
    );
    assert_eq!(stored, [
        "user first",
        "card t1 in_progress build: ",
        "update t1 completed: built",
        "says One.",
        "user second",
        "card t2 in_progress build: ",
        "update t2 completed: built",
        "says Two.",
    ]);
}

/// A replay reads the history up to the position it is given and no row above it, wherever in a
/// page that position falls: a row above it reaches the editor as an event.
#[tokio::test(start_paused = true)]
async fn a_replay_reads_no_row_above_the_position_it_is_given() {
    let fixture = Fixture::new(Vec::new()).await;
    let rounds = (0..REPLAY_PAGE_ENTRIES)
        .map(|turn| text_round(&format!("r{turn}")))
        .collect();
    let session = fixture.session(Permission::Read, rounds).await;
    let mut reader = Reader::attach(&session, editor(), SharedClientState::default()).await;
    for turn in 0..REPLAY_PAGE_ENTRIES {
        within(session.start(says(&format!("p{turn}"))))
            .await
            .expect("admitted");
        reader.until_ended().await;
    }
    let id = session.id().expect("its row");
    let read = async |through: RowPosition| {
        let mut pages = ReplayPages::new(&fixture.runtime, id, through);
        let mut positions = Vec::new();
        while let Some(page) = within(pages.next()).await.expect("the history reads") {
            positions.extend(page.entries.iter().map(|recorded| recorded.position));
        }
        positions
    };
    let whole = read(RowPosition(i64::MAX)).await;
    assert_eq!(whole.len(), REPLAY_PAGE_ENTRIES * 2);
    for rows in 0..=whole.len() {
        let through = match rows {
            0 => RowPosition(0),
            rows => whole[rows - 1],
        };
        assert_eq!(read(through).await, whole[..rows], "through row {rows}");
    }
}

/// A turn that fails answers the prompt with the error, and one stopped by the host answers
/// `cancelled`, as `acp_session_prompt_plain_fail_is_not_retried` and
/// `acp_session_cancel_interrupts_running_prompt` hold through the wire; the words a stopped reply
/// streamed are what a replay says of it.
#[tokio::test(start_paused = true)]
async fn a_failure_answers_the_error_and_a_stop_cancelled() {
    let fixture = Fixture::new(Vec::new()).await;
    let gate = tokio_util::sync::CancellationToken::new();
    let session = fixture
        .session(Permission::Read, vec![
            vec![MockEvent::Fail {
                message: "upstream broke".to_string(),
            }],
            vec![
                MockEvent::Text {
                    text: "partial".to_string(),
                },
                MockEvent::Hold { gate: gate.clone() },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::EndTurn,
                },
            ],
        ])
        .await;
    let mut reader = Reader::attach(&session, editor(), SharedClientState::default()).await;
    within(session.start(says("first")))
        .await
        .expect("admitted");
    let failed = reader.until_ended().await;
    assert!(failed.answer.is_err(), "{failed:?}");

    within(session.start(says("second")))
        .await
        .expect("admitted");
    loop {
        reader.read().await.expect("the session goes on");
        if lines(&reader.said)
            .iter()
            .any(|line| line == "says partial")
        {
            break;
        }
    }
    let stopping = host_stop(&mut reader.updates, &session, None, HostStop::new());
    let stopped = reader.until_ended().await;
    assert_eq!(
        lines(&[Said::Ended(Box::new(TurnAnswer {
            turn: stopped.turn,
            answer: stopped.answer.clone(),
            usage: stopped.usage.clone(),
        }))]),
        ["ended cancelled"]
    );
    within(stopping).await.expect("the stop is answered");
    let stored = thread(&lines(
        &replayed(
            &fixture.runtime,
            &reader.snapshot,
            SharedClientState::default(),
        )
        .await,
    ));
    assert!(
        stored.ends_with(&["user second".to_string(), "says partial".to_string()]),
        "{stored:?}"
    );
}

/// A level another hand set is announced as the modes picker and the options hear of one, and a
/// change of approvals as the options do.
#[tokio::test(start_paused = true)]
async fn a_level_and_approvals_changed_by_another_hand_are_announced() {
    let fixture = Fixture::new(Vec::new()).await;
    let session = fixture.session(Permission::Read, Vec::new()).await;
    let mut reader = Reader::attach(&session, editor(), SharedClientState::default()).await;
    within(session.set(SettingChange::Level(Permission::Workspace)))
        .await
        .expect("set");
    reader.read().await.expect("the record");
    within(session.set(SettingChange::Approvals(false)))
        .await
        .expect("set");
    reader.read().await.expect("the record");
    assert_eq!(lines(&reader.said), [
        "mode workspace",
        "options workspace",
        "options workspace",
    ]);
}

/// An inbox item taken while a round's call runs is shown as the user turn it is, behind the
/// call's result, as `acp_a_fire_due_while_a_tool_call_holds_the_turn_is_read_behind_its_results`
/// holds of a fire against the binary; live as the replay shows it.
#[tokio::test(start_paused = true)]
async fn an_inbox_item_taken_mid_turn_is_echoed_live_and_said_on_a_replay() {
    let build = build(true);
    let fixture = Fixture::new(vec![Arc::clone(&build) as Arc<dyn meka_tools::Tool>]).await;
    let session = fixture
        .session(Permission::Read, vec![
            tool_round(vec![call("t1", "build", serde_json::json!({}))]),
            text_round("Noted."),
        ])
        .await;
    let mut reader = Reader::attach(&session, editor(), SharedClientState::default()).await;
    within(session.start(says("go"))).await.expect("admitted");
    within(build.reached.notified()).await;
    within(session.enqueue(NewInboxItem {
        class: meka_base::conversation::InboxClass::Steer,
        source: None,
        body: "also check the tests".to_string(),
        key: None,
    }))
    .await
    .expect("enqueued");
    build.go.as_ref().expect("held").notify_one();
    reader.until_ended().await;
    let live = thread(&lines(&reader.said));
    let echoed = live
        .iter()
        .find(|line| line.starts_with("user "))
        .expect("the item is echoed");
    assert!(echoed.contains("also check the tests"), "{live:?}");
    let stored = lines(
        &replayed(
            &fixture.runtime,
            &reader.snapshot,
            SharedClientState::default(),
        )
        .await,
    );
    let mut expected = vec!["user go".to_string()];
    expected.extend(live);
    assert_eq!(stored, expected);
}

/// A sub-agent's calls are its parent's call's content while it runs, on the card the parent's
/// call opened. The activity is live alone: a replay has the call and its result.
#[tokio::test(start_paused = true)]
async fn a_sub_agent_s_activity_is_shown_on_its_parent_s_card_live_alone() {
    let fixture = Fixture::new(vec![build(false) as Arc<dyn meka_tools::Tool>]).await;
    let session = fixture
        .session(Permission::Read, vec![
            tool_round(vec![call(
                "s1",
                "agent_spawn",
                serde_json::json!({"prompt": "look around", "background": false}),
            )]),
            text_round("It looked."),
        ])
        .await;
    fixture.scripts.give(vec![
        tool_round(vec![call("c1", "build", serde_json::json!({}))]),
        text_round("child done"),
    ]);
    let mut reader = Reader::attach(&session, editor(), SharedClientState::default()).await;
    within(session.start(says("delegate")))
        .await
        .expect("admitted");
    reader.until_ended().await;
    let live = thread(&lines(&reader.said));
    assert!(live[0].starts_with("card s1 in_progress "), "{live:?}");
    assert!(
        live.iter().any(|line| line == "update s1 -: build"),
        "the sub-agent's call is the card's content: {live:?}"
    );
    assert!(
        live.iter()
            .any(|line| line.starts_with("update s1 completed"))
    );
    let stored = lines(
        &replayed(
            &fixture.runtime,
            &reader.snapshot,
            SharedClientState::default(),
        )
        .await,
    );
    let mut expected = vec!["user delegate".to_string()];
    expected.extend(
        live.into_iter()
            .filter(|line| !line.starts_with("update s1 -")),
    );
    assert_eq!(stored, expected);
}

/// A checklist the model writes is the editor's plan, as `acp_checklist_tool_emits_plan_update`
/// holds against the binary, and a fork says it again.
#[tokio::test(start_paused = true)]
async fn a_checklist_is_the_editor_s_plan() {
    let fixture = Fixture::new(Vec::new()).await;
    let session = fixture
        .session(Permission::Read, vec![
            meka_agent::testing::checklist_call_round(
                "k1",
                "checklist_add",
                serde_json::json!({"items": ["finish the report"]}),
            ),
            text_round("Planned."),
        ])
        .await;
    let mut reader = Reader::attach(&session, editor(), SharedClientState::default()).await;
    within(session.start(says("plan it")))
        .await
        .expect("admitted");
    reader.until_ended().await;
    let live = lines(&reader.said);
    assert!(live.iter().any(|line| line == "plan 1"), "{live:?}");
    assert!(
        matches!(reader.updates.plan_now(), Some(Said::Update(_))),
        "a fork says the plan again"
    );
}

/// A compaction between turns opens its card and closes it with the record's headline, as
/// `a_client_without_the_compaction_entry_sees_a_compaction_as_a_card` holds against the binary; a
/// replay draws the compaction where it happened, as the card a record is, named by its generation.
#[tokio::test(start_paused = true)]
async fn a_compaction_is_a_card_live_and_where_it_happened_on_a_replay() {
    let fixture = Fixture::new(Vec::new()).await;
    let session = fixture
        .session(Permission::Read, vec![
            text_round("one"),
            text_round("Nothing to keep."),
            text_round("a summary"),
        ])
        .await;
    let mut reader = Reader::attach(&session, editor(), SharedClientState::default()).await;
    within(session.start(says("first")))
        .await
        .expect("admitted");
    reader.until_ended().await;
    let before = reader.said.len();
    let compacting = session.compact(meka_runtime::edits::Compact::default());
    reader.until_ended().await;
    within(compacting).await.expect("compacted");
    let live = thread(&lines(&reader.said[before..]));
    assert_eq!(live.len(), 2, "{live:?}");
    assert!(
        live[0].contains("in_progress Compacting the conversation"),
        "{live:?}"
    );
    assert!(
        live[1].starts_with("update ") && live[1].contains(" completed"),
        "{live:?}"
    );
    let stored = lines(
        &replayed(
            &fixture.runtime,
            &reader.snapshot,
            SharedClientState::default(),
        )
        .await,
    );
    assert_eq!(stored[..2], [
        "user first".to_string(),
        "says one".to_string()
    ]);
    assert!(
        stored[2].starts_with("card replayed-1 completed "),
        "{stored:?}"
    );
}

/// A background task's report is a card of its own, from the task told ahead of the row that
/// reports it, as `a_report_read_mid_turn_is_a_card_where_it_landed` holds against the binary, live
/// as on a replay, which reads the session's tasks.
#[tokio::test(start_paused = true)]
async fn a_background_report_is_its_task_s_card_live_and_stored() {
    let build = build(false);
    let fixture = Fixture::new(vec![Arc::new(meka_tools::DetachableForTest(
        Arc::clone(&build) as Arc<dyn meka_tools::Tool>
    )) as Arc<dyn meka_tools::Tool>])
    .await;
    let session = fixture
        .session(Permission::Read, vec![
            tool_round(vec![call(
                "t1",
                "build",
                serde_json::json!({"background": true}),
            )]),
            text_round("Started it."),
        ])
        .await;
    let mut reader = Reader::attach(&session, editor(), SharedClientState::default()).await;
    within(session.start(says("build")))
        .await
        .expect("admitted");
    reader.until_ended().await;
    let live = thread(&lines(&reader.said));
    let report = live
        .iter()
        .find(|line| line.starts_with("card background/"))
        .expect("the report's card");
    assert!(report.contains(" completed "), "{live:?}");
    let stored = lines(
        &replayed(
            &fixture.runtime,
            &reader.snapshot,
            SharedClientState::default(),
        )
        .await,
    );
    assert!(stored.contains(report), "{stored:?}");
}

/// A running command's output is its card's live view, in the text a client without terminal
/// rendering replaces whole, and the card closes on the command's output, as
/// `acp_client_without_terminal_capability_gets_console_text` holds against the binary; a replay
/// has the card and its result, and no view. Real time: the command is a process of its own, and
/// Unix: it is written for a POSIX shell, the binary's own test running one both shells read.
#[cfg(unix)]
#[tokio::test]
async fn a_running_command_s_output_is_its_card_s_live_view_and_not_replayed() {
    let fixture = Fixture::new(Vec::new()).await;
    let session = fixture
        .session(Permission::Unrestricted, vec![
            tool_round(vec![call(
                "x1",
                "shell_execute",
                serde_json::json!({"command": "printf 'one\\ntwo\\n'"}),
            )]),
            text_round("Ran it."),
        ])
        .await;
    let mut reader = Reader::attach(&session, editor(), SharedClientState::default()).await;
    within(session.start(says("run it")))
        .await
        .expect("admitted");
    reader.until_ended().await;
    let live = thread(&lines(&reader.said));
    // However the command's output was split, the view the card last showed is all of it.
    let views: Vec<&String> = live
        .iter()
        .filter(|line| line.starts_with("update x1 -: "))
        .collect();
    assert_eq!(
        views.last().map(|view| view.as_str()),
        Some("update x1 -: ```console\none\ntwo\n```"),
        "{live:?}"
    );
    let closed = "update x1 completed: ```console\none\ntwo\n```";
    assert!(live.iter().any(|line| line == closed), "{live:?}");
    let stored = lines(
        &replayed(
            &fixture.runtime,
            &reader.snapshot,
            SharedClientState::default(),
        )
        .await,
    );
    let mut expected = vec!["user run it".to_string()];
    expected.extend(
        live.iter()
            .filter(|line| !line.starts_with("update x1 -: "))
            .cloned(),
    );
    assert_eq!(stored, expected);
}

/// A schedule's fire opens a turn the editor did not prompt, shown as the user turn it is, so the
/// reply has its question above it, as `acp_schedule_fires_without_a_prompt` holds against the
/// binary; a replay says the same.
#[tokio::test(start_paused = true)]
async fn a_schedule_s_fire_is_shown_as_the_user_turn_it_is() {
    let fixture = Fixture::new(Vec::new()).await;
    let session = fixture
        .session(Permission::Read, vec![text_round("Checked.")])
        .await;
    let mut reader = Reader::attach(&session, editor(), SharedClientState::default()).await;
    let id = session.id().expect("its row");
    within(
        fixture
            .runtime
            .schedules()
            .create(meka_runtime::schedules::NewSchedule {
                session: id,
                prompt: "check the build".to_string(),
                timing: meka_base::schedule::Timing::parse_every("5m").expect("a timing"),
                gate: None,
            }),
    )
    .await
    .expect("scheduled");
    reader.until_ended().await;
    let live = thread(&lines(&reader.said));
    assert_eq!(live.len(), 2, "{live:?}");
    assert!(
        live[0].starts_with("user ") && live[0].contains("check the build"),
        "{live:?}"
    );
    assert_eq!(live[1], "says Checked.");
    let stored = lines(
        &replayed(
            &fixture.runtime,
            &reader.snapshot,
            SharedClientState::default(),
        )
        .await,
    );
    assert_eq!(stored, live);
}

/// A failed turn answers the prompt with the error as the host words it, the provider's own
/// words relayed only where the operator asked, as `acp_session_prompt_plain_fail_is_not_retried`
/// and `an_acp_turn_failure_relays_the_upstream_only_when_the_operator_asked` hold against the
/// binary.
#[tokio::test(start_paused = true)]
async fn a_failed_turn_answers_its_error_relaying_the_provider_only_when_asked() {
    for relay in [false, true] {
        let fixture = Fixture::new(Vec::new()).await;
        let session = fixture
            .session(Permission::Read, vec![vec![MockEvent::Fail {
                message: "upstream broke".to_string(),
            }]])
            .await;
        let mut reader =
            Reader::attach_relaying(&session, editor(), SharedClientState::default(), relay).await;
        within(session.start(says("go"))).await.expect("admitted");
        let ended = reader.until_ended().await;
        let Err(error) = &ended.answer else {
            panic!("{ended:?}");
        };
        let data = error
            .data
            .as_ref()
            .and_then(|data| data.as_str())
            .unwrap_or_default();
        assert_eq!(error.code, agent_client_protocol::ErrorCode::INTERNAL_ERROR);
        assert_eq!(data.contains("upstream broke"), relay, "{data}");
    }
}

/// The options a session is told of: its level among the levels enabled, its profile among those
/// configured, its project among the projects when there is one, and its approvals switch.
#[tokio::test(start_paused = true)]
async fn the_options_say_the_session_s_settings_among_the_choices() {
    let fixture = Fixture::new(Vec::new()).await;
    let installation = fixture.runtime.installation();
    let mut settings = SessionSettings {
        level: Permission::Workspace,
        approvals: false,
        profile: "other".to_string(),
        project: None,
        directory: fixture.work(),
        roots: Vec::new(),
        title: None,
        pinned: false,
    };
    let options = |settings: &SessionSettings, projects: &[String]| {
        let update = super::options::options_update(
            settings,
            &installation.levels(),
            &installation.profiles(),
            projects,
        );
        let value = serde_json::to_value(update).expect("serializes");
        value["configOptions"]
            .as_array()
            .expect("options")
            .iter()
            .map(|option| {
                format!(
                    "{}={} of {}",
                    option["id"].as_str().unwrap_or_default(),
                    option["currentValue"],
                    option["options"]
                        .as_array()
                        .map(|choices| choices
                            .iter()
                            .map(|choice| choice["value"].as_str().unwrap_or_default())
                            .collect::<Vec<_>>()
                            .join(","))
                        .unwrap_or_default()
                )
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(options(&settings, &[]), [
        "permission=\"workspace\" of read,workspace,unrestricted",
        "profile=\"other\" of mock,other",
        "approvals=false of ",
    ]);
    settings.project = Some("notes".to_string());
    assert_eq!(
        options(&settings, &["notes".to_string()])[2],
        "project=\"notes\" of ,notes"
    );
}

/// A steer taken at a checklist nudge is shown after the nudge's stage direction, live as on a
/// replay, which says the direction from the row: the engine tells the direction after the row it
/// annotates.
#[tokio::test(start_paused = true)]
async fn a_steer_taken_at_a_nudge_is_shown_after_its_direction_live_as_on_a_replay() {
    let fixture = Fixture::new(Vec::new()).await;
    let gate = tokio_util::sync::CancellationToken::new();
    let session = fixture
        .session(Permission::Read, vec![
            meka_agent::testing::checklist_call_round(
                "k1",
                "checklist_add",
                serde_json::json!({"items": ["finish the report"]}),
            ),
            vec![
                MockEvent::Text {
                    text: "Planned.".to_string(),
                },
                MockEvent::Hold { gate: gate.clone() },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::EndTurn,
                },
            ],
            text_round("Steered."),
        ])
        .await;
    let mut reader = Reader::attach(&session, editor(), SharedClientState::default()).await;
    within(session.start(says("plan it")))
        .await
        .expect("admitted");
    while !lines(&reader.said)
        .iter()
        .any(|line| line == "says Planned.")
    {
        reader.read().await.expect("the session goes on");
    }
    within(session.enqueue(NewInboxItem {
        class: meka_base::conversation::InboxClass::Steer,
        source: None,
        body: "write it shorter".to_string(),
        key: None,
    }))
    .await
    .expect("enqueued");
    gate.cancel();
    reader.until_ended().await;
    // The live direction counts the nudges, which the row does not keep.
    let uncounted = |lines: Vec<String>| -> Vec<String> {
        lines
            .into_iter()
            .map(|line| {
                let mut kept = String::new();
                let mut rest = line.as_str();
                while let Some(at) = rest.find("(Checklist: ") {
                    kept.push_str(&rest[..at]);
                    kept.push_str("(Checklist)");
                    rest = rest[at..].find(')').map_or("", |end| &rest[at + end + 1..]);
                }
                kept.push_str(rest);
                kept
            })
            .collect()
    };
    let live = uncounted(thread_of(&reader.said));
    let steer = live
        .iter()
        .position(|line| line.starts_with("user ") && line.contains("write it shorter"))
        .expect("the steer is echoed");
    assert!(
        live[steer - 1].ends_with("(Checklist)\n\n"),
        "the direction comes first: {live:?}"
    );
    let stored = uncounted(lines(
        &replayed(
            &fixture.runtime,
            &reader.snapshot,
            SharedClientState::default(),
        )
        .await,
    ));
    let mut expected = vec!["user plan it".to_string()];
    expected.extend(live);
    // Through the steer and the answer to it alike; the notice that the nudges gave up is live
    // alone, as it is no row.
    assert_eq!(stored[..steer + 2], expected[..steer + 2]);
    assert!(stored[steer + 2].starts_with("says Steered."), "{stored:?}");
}

/// An editor that loads a session whose turn is running is told its history, then the running
/// call's card as the history drew it, still running, and the call's result completes that card.
#[tokio::test(start_paused = true)]
async fn a_load_mid_turn_draws_the_history_then_the_turn_in_flight() {
    let build = build(true);
    let fixture = Fixture::new(vec![Arc::clone(&build) as Arc<dyn meka_tools::Tool>]).await;
    let session = fixture
        .session(Permission::Read, vec![
            tool_round(vec![call("t1", "build", serde_json::json!({}))]),
            text_round("Done."),
        ])
        .await;
    // Another observer, until the call's result has started: then the call runs.
    let mut early = within(session.attach(Observer {
        misses_nothing: true,
        ..Observer::default()
    }))
    .await
    .expect("attached");
    within(session.start(says("go"))).await.expect("admitted");
    within(build.reached.notified()).await;
    loop {
        let published = within(early.next()).await.expect("the session goes on");
        if matches!(
            &*published.event,
            Event::Part(meka_runtime::event::PartEvent::Started {
                kind: meka_runtime::event::PartKind::ToolResult { .. },
                ..
            })
        ) {
            break;
        }
    }

    let mut subscription = within(session.attach(Observer {
        misses_nothing: true,
        ..Observer::default()
    }))
    .await
    .expect("attached");
    let attached = within(subscription.next()).await.expect("its snapshot");
    let Event::Attached(snapshot) = &*attached.event else {
        panic!("the first event is the snapshot: {attached:?}");
    };
    let mut updates = Updates::new(
        snapshot,
        EditorThread::Empty,
        SharedClientState::default(),
        false,
    );
    let id = session.id().expect("its row");
    let mut said = replayed_pages(&fixture.runtime, id, snapshot.position, &mut updates).await;
    said.extend(updates.replay_ended());
    said.extend(updates.in_flight());
    assert_eq!(lines(&said), ["user go", "card t1 in_progress build: "]);

    build.go.as_ref().expect("held").notify_one();
    loop {
        let published = within(subscription.next())
            .await
            .expect("the session goes on");
        said.extend(updates.take(&published.event));
        if matches!(said.last(), Some(Said::Ended(_))) {
            break;
        }
    }
    let told = thread(&lines(&said));
    assert_eq!(told, [
        "user go",
        "card t1 in_progress build: ",
        "update t1 completed: built",
        "says Done.",
    ]);
}

/// A client that renders terminals gets one for a running command, claimed as its card opens with
/// the directory it runs in, the command's output appended to it, and the card closed on it with
/// the command's exit code: Zed's path, as
/// `acp_terminal_capable_client_gets_an_agent_owned_terminal` holds against the binary. Real time:
/// the command is a process of its own, and Unix: it is written for a POSIX shell, the binary's own
/// test running one both shells read.
#[cfg(unix)]
#[tokio::test]
async fn a_terminal_rendering_client_gets_the_command_s_terminal() {
    let fixture = Fixture::new(Vec::new()).await;
    let session = fixture
        .session(Permission::Unrestricted, vec![
            tool_round(vec![call(
                "x1",
                "shell_execute",
                serde_json::json!({"command": "printf 'one\\ntwo\\n'; exit 7"}),
            )]),
            text_round("Ran it."),
        ])
        .await;
    let client = SharedClientState::default();
    client.record_initialize(
        serde_json::from_value(serde_json::json!({"_meta": {"terminal_output": true}}))
            .expect("capabilities"),
        None,
    );
    let mut reader = Reader::attach(&session, editor(), client).await;
    within(session.start(says("run it")))
        .await
        .expect("admitted");
    reader.until_ended().await;
    let card: Vec<serde_json::Value> = reader
        .said
        .iter()
        .filter_map(|said| match said {
            Said::Update(update) => Some(serde_json::to_value(update).expect("serializes")),
            _ => None,
        })
        .filter(|value| value["toolCallId"] == "x1")
        .collect();
    let opened = &card[0];
    assert_eq!(opened["content"][0]["type"], "terminal", "{opened}");
    assert_eq!(opened["_meta"]["terminal_info"]["terminal_id"], "x1");
    // The session's directory as Meka records it, which resolves a temporary directory that is a
    // symlink, as macOS's is.
    assert_eq!(
        opened["_meta"]["terminal_info"]["cwd"],
        meka_base::workspace::canonical_for_test(fixture.work())
            .display()
            .to_string()
    );
    let output: String = card
        .iter()
        .filter_map(|update| update["_meta"]["terminal_output"]["data"].as_str())
        .collect();
    assert_eq!(output, "one\ntwo\n");
    let closed = card.last().expect("the card closes");
    assert_eq!(closed["status"], "failed", "{closed}");
    assert_eq!(closed["content"][0]["type"], "terminal");
    assert_eq!(closed["_meta"]["terminal_exit"]["exit_code"], 7);
}

/// A stop the host makes naming a turn that is not running marks nothing: the turn that runs
/// next and fails answers its error.
#[tokio::test(start_paused = true)]
async fn the_host_s_stop_of_a_turn_not_running_marks_nothing() {
    let fixture = Fixture::new(Vec::new()).await;
    let session = fixture
        .session(Permission::Read, vec![vec![MockEvent::Fail {
            message: "upstream broke".to_string(),
        }]])
        .await;
    let mut reader = Reader::attach(&session, editor(), SharedClientState::default()).await;
    let stopped = within(host_stop(
        &mut reader.updates,
        &session,
        Some(Uuid::from_u128(7)),
        HostStop::new(),
    ))
    .await
    .expect("answered");
    assert_eq!(stopped.turn, None);
    within(session.start(says("go"))).await.expect("admitted");
    let ended = reader.until_ended().await;
    assert!(ended.answer.is_err(), "{ended:?}");
}
