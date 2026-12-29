//! The session's task on the real engine, a scripted provider behind it, the store's clock
//! following tokio's paused one. Every test paces itself on an event: the provider was sent a
//! request, a part was published, a tool was reached. A wait a deadlock would make endless is
//! bounded by [`within`], whose timer a paused clock reaches only once nothing at all can run.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use futures::FutureExt;
use meka_agent::{
    Journal, NewSessionRow,
    testing::{build_test_agent, call, tool_round},
};
use meka_base::{
    clock::Clock,
    conversation::{ContentBlock, Conversation, Event as LogEvent, Message, PromptRetention},
    error::{MekaError, Result},
    fs::FileLock,
    image::ImageSource,
    permission::{EnabledPermissions, Permission, SharedPermission},
    ports::{Asks, Files},
    turn::{CancelReason, TurnEnding, TurnSource, TurnStatus},
};
use meka_provider::{
    ResolvedProfile,
    mock::{MockEvent, MockProvider, MockStopReason, text_round},
};
use meka_store::{RecordedEvent, Store, TurnSweep};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::*;
use crate::{
    event::{HistoryChange, PartKind, Published, ReadFrom},
    handle::TurnInput,
    process::WeakRuntime,
    prompt::{AllowingAsks, Asking},
    sink::Sink,
    stream::{Entering, ProcessEvent, ProcessStream, ProcessSubscription, Sharing},
    tree::SessionRuns,
};

fn start_of_the_tests() -> DateTime<Utc> {
    "2030-01-01T00:00:00Z".parse().expect("a time")
}

/// What a turn whose task died failed on, as every host is told.
const TASK_DIED: &str = "the turn's task ended before the turn did";

async fn store() -> Store {
    Store::with_clock_for_test(Clock::following_tokio_for_test(start_of_the_tests())).await
}

/// `future`, which must end: under a paused clock the bound is reached only when nothing else can
/// run, which is a deadlock.
pub(crate) async fn within<T>(future: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(3600), future)
        .await
        .expect("the session does not wait forever")
}

// The parts of a session, built as `crates/meka-runtime/src/sink/tests.rs` builds them.

/// What a session is opened with in a test.
pub(crate) struct Setup {
    rounds: Vec<Vec<MockEvent>>,
    tools: Vec<Arc<dyn meka_tools::Tool>>,
    written: bool,
    seed: Vec<Message>,
    slots: Arc<dyn TurnSlots>,
    bound: Option<usize>,
    journal: Option<Arc<Trap>>,
    blind: bool,
    occupancy: Option<u64>,
    checklist: bool,
    enabled: Option<EnabledPermissions>,
    compacted: bool,
    dies_at_session_started: bool,
    /// Where the turn's task says it is past announcing its turn, and what lets it go on.
    held_after_turn_started: Option<(Arc<Notify>, Arc<Notify>)>,
    /// A context window this small, which the engine compacts itself to stay under.
    window: Option<u64>,
    opens_turns: bool,
    mcp_down: bool,
    /// With an optional MCP server that never connects, waited for up to this grace.
    mcp_connecting: Option<Duration>,
    /// The background ceiling, when background work is on.
    background: Option<usize>,
    answers: Option<ClientAnswers>,
    /// Where the session's asker is handed out, for a test that asks as one of its sub-agents.
    asker: Option<Arc<std::sync::OnceLock<Arc<Asking>>>>,
    approving: Option<Permission>,
    file_tools: bool,
    blocking: bool,
    /// The MCP servers its registry is attached to the client for, as a session's build attaches
    /// it: each configured and disabled, so its tools are what a test lists for it.
    following: Vec<String>,
    /// What the client lists for those servers before the registry is built: each server, its
    /// eager tools and its deferred ones, named in full.
    listed: Vec<(String, Vec<String>, Vec<String>)>,
    /// A client whose servers are connected, its registry attached to it as a session's build
    /// attaches it.
    connected: Option<Arc<meka_mcp::McpClientManager>>,
    idle_release: Option<Duration>,
    stream: Arc<ProcessStream>,
    /// How the process states an error on an inbox item it puts off or gives up on.
    item_error_text: Option<ItemErrorText>,
    /// How the process words the error in the reason an item keeps once it is given up on for
    /// that error.
    item_reason_text: Option<ItemErrorText>,
    /// The store and the row a session opened before was let go on, which this one opens again.
    reopened: Option<(Store, Uuid)>,
    /// Whether a session let go for idleness is deleted.
    delete_when_idle: bool,
}

/// A session opened in a test, and what the test reads beside it.
pub(crate) struct Opened {
    pub(crate) handle: SessionHandle,
    pub(crate) store: Store,
    pub(crate) provider: Arc<MockProvider>,
    /// The session's row, when it was written ahead of the first turn.
    pub(crate) row: Option<Uuid>,
    /// What the sink reads to know whether reasoning is shown.
    shows_reasoning: Arc<AtomicBool>,
    /// The engine, whose cells a turn reads.
    pub(crate) agent: Arc<Agent>,
    /// The MCP client the engine's turns are gated by, or its registry follows, kept for as long
    /// as the session.
    pub(crate) mcp: Option<Arc<meka_mcp::McpClientManager>>,
    /// The sink's channel, on which a test asks what the engine asks of the session's runs.
    pub(crate) reports: tokio::sync::mpsc::Sender<Report>,
    /// The process stream the session shares with, as a root's.
    pub(crate) stream: Arc<ProcessStream>,
}

/// How long a held turn runs on with nobody attached, in every test.
pub(crate) const GRACE: Duration = Duration::from_secs(30);

/// How long an inbox item is tried again for, from its enqueue, in every test.
const CEILING: Duration = Duration::from_secs(60);

/// How long a closing session waits for its runs, in every test.
pub(crate) const RUN_GRACE: Duration = Duration::from_secs(5);

/// The profiles a test's installation configures: these names, each on the scripted provider.
struct Configured {
    /// Every profile is this one under its own name: what the session was built on.
    configured: ResolvedProfile,
    names: Vec<String>,
}

#[async_trait]
impl Profiles for Configured {
    async fn resolve(&self, name: &str) -> Result<ResolvedProfile> {
        if !self.names.iter().any(|known| known == name) {
            return Err(MekaError::ProfileNotConfigured {
                name: name.to_string(),
                known: self.names.clone(),
            });
        }
        Ok(ResolvedProfile {
            profile: name.to_string(),
            ..self.configured.clone()
        })
    }

    fn fit(&self, name: &str) -> ProfileFit {
        ProfileFit {
            reads_images: self
                .names
                .iter()
                .any(|known| known == name)
                .then_some(self.configured.vision),
        }
    }
}

impl Setup {
    pub(crate) fn new(rounds: Vec<Vec<MockEvent>>) -> Self {
        Self {
            rounds,
            tools: Vec::new(),
            written: true,
            seed: Vec::new(),
            slots: Arc::new(Unlimited),
            bound: None,
            journal: None,
            blind: false,
            occupancy: None,
            checklist: false,
            enabled: None,
            compacted: false,
            dies_at_session_started: false,
            held_after_turn_started: None,
            window: None,
            opens_turns: true,
            mcp_down: false,
            mcp_connecting: None,
            background: None,
            answers: None,
            asker: None,
            approving: None,
            file_tools: false,
            blocking: false,
            following: Vec::new(),
            listed: Vec::new(),
            connected: None,
            idle_release: None,
            stream: Arc::new(ProcessStream::new(
                &Clock::following_tokio_for_test(start_of_the_tests()),
                256,
            )),
            item_error_text: None,
            item_reason_text: None,
            reopened: None,
            delete_when_idle: false,
        }
    }

    /// Deleting the session once it is let go for idleness, when nothing in its tree is pinned or
    /// scheduled.
    fn deleting_when_idle(mut self) -> Self {
        self.delete_when_idle = true;
        self
    }

    /// Opening the session of `row` again, on `store`, as a process does once the session it
    /// served was let go.
    fn reopened(mut self, store: &Store, row: Uuid) -> Self {
        self.reopened = Some((store.clone(), row));
        self
    }

    /// Stating an error on an inbox item it puts off or gives up on as `text` does.
    fn stating(mut self, text: ItemErrorText) -> Self {
        self.item_error_text = Some(text);
        self
    }

    /// Wording the error in a given-up item's reason as `text` does.
    fn wording(mut self, text: ItemErrorText) -> Self {
        self.item_reason_text = Some(text);
        self
    }

    /// With `server` listing `eager` and `deferred` before the registry is built.
    fn listed(mut self, server: &str, eager: &[&str], deferred: &[&str]) -> Self {
        let named = |names: &[&str]| names.iter().map(|name| name.to_string()).collect();
        self.listed
            .push((server.to_string(), named(eager), named(deferred)));
        self
    }

    /// With a registry attached to an MCP client of `servers`, as a session's build attaches it.
    pub(crate) fn following(mut self, servers: &[&str]) -> Self {
        self.following = servers.iter().map(|server| server.to_string()).collect();
        self
    }

    /// With a registry attached to `stub`'s client, its server connected, as a session's build
    /// attaches it.
    pub(crate) fn connected_to(mut self, stub: &McpStub) -> Self {
        self.connected = Some(Arc::clone(&stub.manager));
        self
    }

    /// Let go `after` its last activity, while nothing holds it.
    pub(crate) fn idle_after(mut self, after: Duration) -> Self {
        self.idle_release = Some(after);
        self
    }

    /// On an engine that asks for whole replies, which tells of a reply's calls as it runs them.
    pub(crate) fn blocking(mut self) -> Self {
        self.blocking = true;
        self
    }

    /// With prompts: the session's asker in place of the stand-in that allows everything, on a
    /// session created with `answers`.
    pub(crate) fn asking(mut self, answers: ClientAnswers) -> Self {
        self.answers = Some(answers);
        self
    }

    /// Hand the session's asker out through `slot` as the session opens; with [`Self::asking`].
    pub(crate) fn asker_into(mut self, slot: Arc<std::sync::OnceLock<Arc<Asking>>>) -> Self {
        self.asker = Some(slot);
        self
    }

    /// At `level`, with the approvals switch on: a call above it is put to a person.
    pub(crate) fn approving_at(mut self, level: Permission) -> Self {
        self.approving = Some(level);
        self
    }

    /// With the file tools, `file_read`, `file_edit` and `file_write`.
    pub(crate) fn file_tools(mut self) -> Self {
        self.file_tools = true;
        self
    }

    /// With background work, whose outcomes ride with a turn and earn one of their own.
    pub(crate) fn with_background(self) -> Self {
        self.with_background_up_to(2)
    }

    /// [`Self::with_background`], `max` calls at once.
    pub(crate) fn with_background_up_to(mut self, max: usize) -> Self {
        self.background = Some(max);
        self
    }

    /// In a process that opens no turn on its own for what waits for the session.
    pub(crate) fn serving_nothing(mut self) -> Self {
        self.opens_turns = false;
        self
    }

    /// With a required MCP server that is down, which refuses every turn at its admission.
    fn gated_by_a_server_down(mut self) -> Self {
        self.mcp_down = true;
        self
    }

    /// With an optional MCP server that never connects, which a turn waits for up to `grace`.
    fn waiting_on_a_server_for(mut self, grace: Duration) -> Self {
        self.mcp_connecting = Some(grace);
        self
    }

    /// With the seed compacted away: the conversation the session opens on is a summary that
    /// holds no words of a person's, while the log behind it still has the seed.
    fn compacted(mut self) -> Self {
        self.compacted = true;
        self
    }

    /// An engine whose turn's task dies as it says the session started, once the journal has
    /// reported the session's row and the engine has set its own cell.
    fn dying_at_session_started(mut self) -> Self {
        self.dies_at_session_started = true;
        self
    }

    /// An engine whose turn's task, once it has announced its first turn, says so on `reached` and
    /// waits for `open`, ahead of its opening's read of the inbox.
    fn held_after_turn_started(mut self, reached: Arc<Notify>, open: Arc<Notify>) -> Self {
        self.held_after_turn_started = Some((reached, open));
        self
    }

    /// An engine that compacts on its own, on a context window of `window` tokens.
    fn compacting_on_a_window_of(mut self, window: u64) -> Self {
        self.window = Some(window);
        self
    }

    /// In an installation that enables only `enabled` of the levels.
    fn enabling(mut self, enabled: EnabledPermissions) -> Self {
        self.enabled = Some(enabled);
        self
    }

    /// With the checklist tools.
    fn checklist(mut self) -> Self {
        self.checklist = true;
        self
    }

    pub(crate) fn tools(mut self, tools: Vec<Arc<dyn meka_tools::Tool>>) -> Self {
        self.tools = tools;
        self
    }

    /// A session whose row its first turn writes.
    pub(crate) fn unwritten(mut self) -> Self {
        self.written = false;
        self
    }

    fn seeded(mut self, seed: Vec<Message>) -> Self {
        self.seed = seed;
        self
    }

    pub(crate) fn slots(mut self, slots: Arc<dyn TurnSlots>) -> Self {
        self.slots = slots;
        self
    }

    /// A sink whose channel holds `reports`.
    fn holding(mut self, reports: usize) -> Self {
        self.bound = Some(reports);
        self
    }

    /// The engine's journal with `trap` in it.
    pub(crate) fn trapped(mut self, trap: Arc<Trap>) -> Self {
        self.journal = Some(trap);
        self
    }

    /// On a profile that reads no images.
    fn blind(mut self) -> Self {
        self.blind = true;
        self
    }

    /// An engine that compacts on its own, its context `occupancy` tokens full.
    fn compacting_at(mut self, occupancy: u64) -> Self {
        self.occupancy = Some(occupancy);
        self
    }

    /// The session's parts, its store, its provider, its row when one was written ahead of the
    /// first turn, and the MCP client its engine's tools are gated by, when there is one, which
    /// lives as long as the session does.
    async fn parts(
        self,
    ) -> (
        SessionParts,
        Store,
        Arc<MockProvider>,
        Option<Uuid>,
        Option<Arc<meka_mcp::McpClientManager>>,
        tokio::sync::mpsc::Sender<Report>,
    ) {
        let (store, row) = match self.reopened {
            Some((store, row)) => (store, Some(row)),
            None => {
                let store = store().await;
                let row = if self.written {
                    Some(
                        store
                            .create_session(None, "test-profile".to_string())
                            .await
                            .expect("a session"),
                    )
                } else {
                    None
                };
                (store, row)
            }
        };
        if let Some(row) = row
            && !self.seed.is_empty()
        {
            store
                .save_events_atomic_marking_inbox(
                    row,
                    self.seed
                        .into_iter()
                        .map(LogEvent::Append)
                        .collect::<Vec<_>>(),
                    &[],
                    None,
                )
                .await
                .expect("seeded");
        }
        if let Some(row) = row
            && self.compacted
        {
            let summary = Message {
                role: Role::User,
                content: vec![ContentBlock::Summary {
                    text: "what was said".to_string(),
                }],
                provider_fields: None,
            };
            let boundary = LogEvent::CompactBoundary {
                summary,
                replaced_count: store
                    .load_conversation(row)
                    .await
                    .expect("the conversation")
                    .conversation
                    .len(),
                record: meka_base::conversation::CompactionRecord::for_test(),
                loaded_tools_snapshot: Default::default(),
                checklist_snapshot: Default::default(),
            };
            store
                .save_compaction(row, &boundary, &[], None)
                .await
                .expect("compacted");
        }
        let conversation = match row {
            Some(row) => {
                store
                    .load_conversation(row)
                    .await
                    .expect("the conversation")
                    .conversation
            }
            None => Conversation::new(),
        };
        let provider = Arc::new(MockProvider::from_rounds(self.rounds));
        let registry = meka_tools::ToolRegistry::for_test(self.tools);
        let servers: Vec<_> = if self.mcp_down {
            let mut bridge = meka_base::config::McpServerConfig::for_test("bridge");
            bridge.required = Some(true);
            vec![bridge]
        } else if self.mcp_connecting.is_some() {
            vec![meka_base::config::McpServerConfig::for_test("slow")]
        } else {
            self.following
                .iter()
                .map(|name| {
                    let mut server = meka_base::config::McpServerConfig::for_test(name);
                    server.disabled = Some(true);
                    server
                })
                .collect()
        };
        let mcp = if let Some(manager) = &self.connected {
            Some(Arc::clone(manager))
        } else if servers.is_empty() {
            None
        } else {
            Some(
                meka_mcp::McpClientManager::prepare(
                    &servers,
                    None,
                    None,
                    meka_mcp::McpClientContext::new(),
                    meka_base::config::DEFAULT_MCP_TOOL_TIMEOUT,
                )
                .await
                .expect("the MCP client prepares"),
            )
        };
        let mut agent = match &mcp {
            Some(manager) => meka_agent::testing::build_test_agent_on(
                meka_tools::session::SessionMaterials {
                    mcp_manager: Some(Arc::downgrade(manager)),
                    ..meka_tools::session::SessionMaterials::for_test(store.clone())
                },
                ResolvedProfile {
                    provider: provider.clone(),
                    profile: "test-profile".to_string(),
                    context_window: 0,
                    vision: true,
                    max_output_tokens: None,
                },
                Arc::new(meka_base::ports::Unattended),
                Arc::new(meka_base::ports::Unattended),
                registry,
            ),
            None => build_test_agent(provider.clone(), registry, &store),
        };
        if let Some(row) = row {
            agent.cells().session_id.set(row);
        }
        if let Some(manager) = mcp
            .as_ref()
            .filter(|_| !self.following.is_empty() || self.connected.is_some())
        {
            for (server, eager, deferred) in &self.listed {
                publish(manager, server, eager, deferred).await;
            }
            // What leaves a listed tool deferred to the model rather than withheld from it.
            if self
                .listed
                .iter()
                .any(|(_, _, deferred)| !deferred.is_empty())
            {
                agent.tool_registry().register_load_tool_for_test();
            }
            let subscription = meka_tools::mcp_adapter::attach_session_registry(
                manager,
                agent.tool_registry().clone(),
            )
            .await;
            agent.hold_mcp_subscription(subscription);
        }
        if self.blind {
            agent.set_provider(ResolvedProfile {
                provider: provider.clone(),
                profile: "test-profile".to_string(),
                context_window: 0,
                vision: false,
                max_output_tokens: None,
            });
        }
        if self.checklist {
            meka_agent::testing::register_checklist_tools(&agent, &store);
        }
        if let Some(max) = self.background {
            agent.enable_background_for_test(max);
        }
        if let Some(grace) = self.mcp_connecting {
            agent = agent.with_mcp_grace_for_test(grace);
        }
        if self.blocking {
            agent = agent.blocking_for_test();
        }
        if let Some(occupancy) = self.occupancy {
            agent = agent.compacting_for_test();
            agent.cells().record_context_tokens(occupancy);
        }
        if let Some(window) = self.window {
            agent = agent.compacting_for_test();
            agent.set_provider(ResolvedProfile {
                provider: provider.clone(),
                profile: "test-profile".to_string(),
                context_window: window,
                vision: true,
                max_output_tokens: None,
            });
        }
        if let Some(enabled) = self.enabled {
            agent.set_permission_for_test(SharedPermission::new(Permission::Read, enabled));
        }
        if let Some(level) = self.approving {
            agent.cells().permission.set_unchecked(level);
            agent.cells().permission.set_approvals(true);
        }
        if self.file_tools {
            agent
                .tool_registry()
                .register_file_tools_for_test(agent.cells().site());
        }
        let settings = SessionSettings {
            level: agent.cells().permission.get(),
            approvals: agent.cells().permission.approvals(),
            profile: agent.profile(),
            project: agent.project(),
            directory: agent.cells().cwd.get(),
            roots: agent.cells().roots.get(),
            title: None,
            pinned: false,
        };
        let shows_reasoning = Arc::new(AtomicBool::new(false));
        let (sender, reports) = match self.bound {
            Some(bound) => tokio::sync::mpsc::channel(bound),
            None => Sink::channel(),
        };
        let desk = Arc::new(Desk::default());
        let (asks, files): (Arc<dyn Asks>, Arc<dyn Files>) = match self.answers {
            Some(answers) => {
                let asking = Arc::new(Asking::new(sender.clone(), answers, Arc::clone(&desk)));
                if let Some(slot) = &self.asker {
                    assert!(
                        slot.set(Arc::clone(&asking)).is_ok(),
                        "one session per slot"
                    );
                }
                (Arc::clone(&asking) as Arc<dyn Asks>, asking)
            }
            None => (Arc::new(AllowingAsks), Arc::new(AllowingAsks)),
        };
        let runs = Arc::new(SessionRuns::new(
            sender.clone(),
            store.clone(),
            WeakRuntime::gone_for_test(),
        ));
        let reports_sender = sender.clone();
        let sink = Sink::on(store.clone(), sender, Arc::clone(&shows_reasoning));
        let write_order = sink.write_order();
        if self.dies_at_session_started {
            agent.set_ports_for_test(Arc::new(DiesAtSessionStarted(sink.clone())), asks, files);
        } else if let Some((reached, open)) = self.held_after_turn_started {
            agent.set_ports_for_test(
                Arc::new(HeldAfterTurnStarted {
                    sink: sink.clone(),
                    reached,
                    open,
                    held: AtomicBool::new(false),
                }),
                asks,
                files,
            );
        } else {
            agent.set_ports_for_test(sink.clone(), asks, files);
        }
        let journal: Arc<dyn Journal> = match self.journal {
            Some(trap) => Arc::new(Trapped {
                sink,
                store: store.clone(),
                trap,
            }),
            None => sink,
        };
        let (interrupts, waiting) = tokio::sync::watch::channel(Vec::new());
        let arrivals = Arc::new(crate::arrivals::SessionArrivals::new(
            waiting,
            reports_sender.clone(),
        ));
        // The engine asks the session what arrives, as every process builds it: an engine that
        // reads the store itself sees an interrupt no process told the session of, and takes a
        // boundary's items outside the order of the session's channel.
        let engine_arrivals = Arc::clone(&arrivals) as Arc<dyn meka_agent::Arrivals>;
        let agent = Arc::new(
            agent
                .with_journal_for_test(journal)
                .with_runs_for_test(runs)
                .with_arrivals_for_test(engine_arrivals),
        );
        let intake = Intake::open(store.clone(), row)
            .await
            .expect("the intake opens");
        let configured = agent.cells().profile.current();
        let parts = SessionParts {
            agent,
            store: store.clone(),
            conversation,
            settings,
            profiles: Arc::new(Configured {
                configured,
                names: vec!["test-profile".to_string(), "other-profile".to_string()],
            }),
            reattach_grace: GRACE,
            inbox_retry_ceiling: CEILING,
            item_error_text: self.item_error_text,
            item_reason_text: self.item_reason_text,
            opens_turns: self.opens_turns,
            intake,
            reports,
            shows_reasoning,
            slots: Arc::clone(&self.slots),
            mark: HighWaterMark::default(),
            replay_events: 256,
            answers: self.answers.unwrap_or_default(),
            desk,
            residency: Box::new(Unregistered),
            idle_release: self.idle_release,
            delete_when_idle: self.delete_when_idle,
            run_grace: RUN_GRACE,
            follows_the_client: true,
            interrupts,
            write_order,
            tee: Tee::new(
                &self.stream,
                Sharing::Root,
                self.slots,
                row.map_or(Entering::Unwritten, Entering::Stored),
            ),
            config: Arc::new(meka_base::config::ResolvedConfig::resolve(
                meka_base::config::CliOverrides::default(),
                &meka_base::config::Environment::default(),
                &meka_base::paths::Directories::new(None, None),
            )),
            arrivals,
            children: crate::tree::Children::new(tokio::sync::mpsc::unbounded_channel().1),
            parent_call: None,
            waiting: Vec::new(),
        };
        (parts, store, provider, row, mcp, reports_sender)
    }

    pub(crate) async fn open(self) -> Opened {
        let stream = Arc::clone(&self.stream);
        let (parts, store, provider, row, mcp, reports) = self.parts().await;
        let shows_reasoning = Arc::clone(&parts.shows_reasoning);
        let agent = Arc::clone(&parts.agent);
        Opened {
            handle: open(row, async move { Ok(parts) }).0,
            store,
            provider,
            row,
            shows_reasoning,
            agent,
            mcp,
            reports,
            stream,
        }
    }
}

/// The stub MCP server of `crates/meka-mcp/tests/fixtures` serving `state` as the server `stub`,
/// connected through the connector's door as every host connects one, on the client a process
/// prepares for a `config.toml` that names it: its tools callable at `read` and declared from the
/// first request. The requests it is sent are logged, one a line. A real child process, so a test
/// over it runs on the real clock.
pub(crate) struct McpStub {
    directory: tempfile::TempDir,
    pub(crate) manager: Arc<meka_mcp::McpClientManager>,
}

impl McpStub {
    /// The stub serving `state`, run by `python3`.
    pub(crate) async fn connected(state: serde_json::Value) -> Self {
        Self::connected_running(state, |stub_args, _| ("python3".to_string(), stub_args)).await
    }

    /// [`Self::connected`], the server's command and arguments being what `command` makes of the
    /// stub's own arguments and its state file.
    pub(crate) async fn connected_running(
        mut state: serde_json::Value,
        command: impl FnOnce(Vec<String>, &std::path::Path) -> (String, Vec<String>),
    ) -> Self {
        let directory = tempfile::tempdir().expect("a directory");
        state["log"] = serde_json::Value::String(directory.path().join(LOG).display().to_string());
        let state_file = directory.path().join("state.json");
        std::fs::write(&state_file, state.to_string()).expect("the stub's state");
        let fixture = format!(
            "{}/../meka-mcp/tests/fixtures/mcp_stub_server.py",
            env!("CARGO_MANIFEST_DIR")
        );
        let (command, args) = command(vec![fixture, state_file.display().to_string()], &state_file);
        let config = directory.path().join("config");
        std::fs::create_dir_all(&config).expect("a directory");
        std::fs::write(
            config.join("config.toml"),
            format!(
                "[[mcp.servers]]\nname = \"stub\"\ntransport = \"stdio\"\ncommand = {command:?}\n\
                 args = {args:?}\npermission = \"read\"\ndeferral = \"eager\"\n"
            ),
        )
        .expect("the config");
        let resolved = meka_base::config::ResolvedConfig::resolve(
            meka_base::config::CliOverrides::default(),
            &meka_base::config::Environment::default(),
            &meka_base::paths::Directories::new(Some(config), Some(directory.path().join("data"))),
        );
        let manager =
            crate::assembly::prepare_mcp_client(&resolved, Store::for_test().await.token_store())
                .await
                .expect("a client");
        let entry = manager.server_entry("stub").expect("its entry");
        meka_mcp::testing::connect_one(entry, Arc::clone(&manager), Duration::from_secs(20)).await;
        Self { directory, manager }
    }

    /// The methods of the requests the stub was sent, each with its params, in order.
    pub(crate) fn requests(&self) -> Vec<(String, serde_json::Value)> {
        std::fs::read_to_string(self.directory.path().join(LOG))
            .unwrap_or_default()
            .lines()
            .map(|line| {
                let request: serde_json::Value = serde_json::from_str(line).expect("a request");
                (
                    request["method"].as_str().unwrap_or_default().to_string(),
                    request["params"].clone(),
                )
            })
            .collect()
    }
}

/// The file in an [`McpStub`]'s directory its requests are logged in.
const LOG: &str = "requests.jsonl";

/// The sink's events, but for the session's start, which kills the turn's task.
struct DiesAtSessionStarted(Arc<Sink>);

#[async_trait]
impl meka_base::ports::Events for DiesAtSessionStarted {
    async fn emit(&self, event: meka_base::ports::EngineEvent) {
        if matches!(event, meka_base::ports::EngineEvent::SessionStarted { .. }) {
            die();
        }
        meka_base::ports::Events::emit(&*self.0, event).await;
    }

    fn may_retry_silently(&self) -> bool {
        true
    }
}

/// The sink's events, but for the first turn's start, after which the turn's task says it got
/// there and waits to be let go.
struct HeldAfterTurnStarted {
    sink: Arc<Sink>,
    reached: Arc<Notify>,
    open: Arc<Notify>,
    held: AtomicBool,
}

#[async_trait]
impl meka_base::ports::Events for HeldAfterTurnStarted {
    async fn emit(&self, event: meka_base::ports::EngineEvent) {
        let started = matches!(event, meka_base::ports::EngineEvent::TurnStarted { .. });
        meka_base::ports::Events::emit(&*self.sink, event).await;
        if started && !self.held.swap(true, Ordering::SeqCst) {
            self.reached.notify_one();
            self.open.notified().await;
        }
    }

    fn may_retry_silently(&self) -> bool {
        true
    }
}

/// Slots without a limit, for a process that sets none and never leaves.
pub(crate) struct Unlimited;

impl TurnSlots for Unlimited {
    fn take(&self, _waiter: Option<&SessionHandle>) -> Result<TurnSlot> {
        Ok(TurnSlot::new(|| {}))
    }

    fn is_leaving(&self) -> bool {
        false
    }
}

/// The residency of a session no process registers.
struct Unregistered;

impl Residency for Unregistered {
    fn leaving(&self) {}

    fn leave_if_idle(
        &self,
        _idle_for: Duration,
        unasked: &dyn Fn() -> bool,
    ) -> std::result::Result<(), Stays> {
        if unasked() { Ok(()) } else { Err(Stays::Asked) }
    }
}

/// Slots without a limit that say when one is given back: how a test knows that a turn nobody
/// watches has ended.
pub(crate) struct GivenBack(pub(crate) Arc<Notify>);

impl TurnSlots for GivenBack {
    fn take(&self, _waiter: Option<&SessionHandle>) -> Result<TurnSlot> {
        let given_back = Arc::clone(&self.0);
        Ok(TurnSlot::new(move || given_back.notify_one()))
    }

    fn is_leaving(&self) -> bool {
        false
    }
}

/// Slots for `free` turns at once, which every session built on one clone shares.
struct Capped(Arc<std::sync::Mutex<usize>>);

impl Capped {
    fn at(free: usize) -> Arc<Self> {
        Arc::new(Self(Arc::new(std::sync::Mutex::new(free))))
    }
}

impl TurnSlots for Capped {
    fn take(&self, _waiter: Option<&SessionHandle>) -> Result<TurnSlot> {
        let mut free = meka_base::sync::lock(&self.0);
        let Some(left) = free.checked_sub(1) else {
            return Err(MekaError::TooManyTurns {
                retry_after: Duration::from_secs(1),
            });
        };
        *free = left;
        let slots = Arc::clone(&self.0);
        Ok(TurnSlot::new(move || *meka_base::sync::lock(&slots) += 1))
    }

    fn is_leaving(&self) -> bool {
        false
    }
}

/// A process that is leaving.
struct Leaving;

impl TurnSlots for Leaving {
    fn take(&self, _waiter: Option<&SessionHandle>) -> Result<TurnSlot> {
        Err(MekaError::Leaving)
    }

    fn is_leaving(&self) -> bool {
        true
    }
}

/// Where in the engine's journal a [`Trap`] is set.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Spot {
    /// The session's row, written at the first turn, before the turn's.
    SessionsRow,
    /// The turn's row, written before the engine announces the turn.
    TurnsRow,
    /// The close of the turn's row.
    RowsClose,
    /// A round's save.
    RoundsSave,
    /// A rewind's save.
    RewindsSave,
    /// A save of one row, the opening's prompt's first.
    EventSave,
    /// The save of a prompt's withdrawal, which offers its items again.
    ResetsSave,
}

/// What a [`Trap`] does where it is set.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Act {
    /// Kill the turn's task, with a panic: once its spot's write is done, or ahead of the session's
    /// row.
    Die,
    /// Refuse the write, which leaves the store as it was.
    Refuse,
    /// Say it was reached, and wait to be let go.
    Hold,
    /// Write straight to the store, past the sink, and then kill the turn's task: the store took
    /// the write, and no report of it came.
    WriteThenDie,
    /// Say it was reached, wait to be let go, and then refuse the write.
    HoldThenRefuse,
    /// Say it was reached once its write is made and reported, and go on.
    Tell,
    /// Write, and hold the sink between the write and its report: say it was reached, wait to be
    /// let go, and say it again once the report is sent and the write order let go.
    HoldBeforeItsReport,
    /// Write and report, say it was reached, wait to be let go, and then kill the turn's task: the
    /// store took the write before the engine saw it answered.
    HoldThenDie,
}

/// Traps in the engine's journal, each sprung the first time the engine passes its spot: a turn
/// whose task dies, whose write is refused or that waits, where nothing outside the engine can
/// reach it.
pub(crate) struct Trap {
    sets: Vec<(Spot, Act, AtomicBool)>,
    pub(crate) reached: Notify,
    pub(crate) open: Notify,
}

impl Trap {
    pub(crate) fn at(spot: Spot, act: Act) -> Arc<Self> {
        Self::all(&[(spot, act)])
    }

    /// Traps at each of `sets`; two at one spot are sprung in turn, at its first pass and its
    /// second.
    pub(crate) fn all(sets: &[(Spot, Act)]) -> Arc<Self> {
        Arc::new(Self {
            sets: sets
                .iter()
                .map(|(spot, act)| (*spot, *act, AtomicBool::new(true)))
                .collect(),
            reached: Notify::new(),
            open: Notify::new(),
        })
    }

    /// What the trap does at `here`, the first time the engine passes it.
    fn sprung(&self, here: Spot) -> Option<Act> {
        self.sets
            .iter()
            .find(|(spot, _, armed)| *spot == here && armed.load(Ordering::SeqCst))
            .and_then(|(_, act, armed)| armed.swap(false, Ordering::SeqCst).then_some(*act))
    }
}

fn die() -> ! {
    panic!("the turn's task dies where the test put the trap");
}

/// The sink's journal, with traps in it.
struct Trapped {
    sink: Arc<Sink>,
    store: Store,
    trap: Arc<Trap>,
}

#[async_trait]
impl Journal for Trapped {
    async fn ensure_session(
        &self,
        row: NewSessionRow,
    ) -> Result<(Uuid, std::result::Result<FileLock, MekaError>)> {
        if self.trap.sprung(Spot::SessionsRow) == Some(Act::Die) {
            die();
        }
        self.sink.ensure_session(row).await
    }

    async fn open_turn(
        &self,
        session_id: Uuid,
        turn_id: Uuid,
        source: TurnSource,
        permission: Permission,
        started_at: DateTime<Utc>,
    ) -> Result<()> {
        let act = self.trap.sprung(Spot::TurnsRow);
        match act {
            Some(Act::Refuse) => {
                return Err(MekaError::Database(
                    "the test refuses the turn's row".to_string(),
                ));
            }
            Some(Act::Hold) => {
                self.trap.reached.notify_one();
                self.trap.open.notified().await;
            }
            _ => {}
        }
        self.sink
            .open_turn(session_id, turn_id, source, permission, started_at)
            .await?;
        if act == Some(Act::Die) {
            die();
        }
        Ok(())
    }

    async fn close_turn(&self, turn_id: Uuid, ending: &TurnEnding) -> Result<()> {
        match self.trap.sprung(Spot::RowsClose) {
            Some(Act::Die) => die(),
            Some(Act::Hold) => {
                self.trap.reached.notify_one();
                self.trap.open.notified().await;
            }
            _ => {}
        }
        self.sink.close_turn(turn_id, ending).await
    }

    async fn save_event(
        &self,
        session_id: Uuid,
        event: &LogEvent,
        marking: &[Uuid],
        outcomes: &[String],
        turn: Option<Uuid>,
    ) -> Result<i64> {
        let act = self.trap.sprung(Spot::EventSave);
        if act == Some(Act::Refuse) {
            return Err(MekaError::Database("the test refuses the row".to_string()));
        }
        if act == Some(Act::Hold) {
            self.trap.reached.notify_one();
            self.trap.open.notified().await;
        }
        let saved = self
            .sink
            .save_event(session_id, event, marking, outcomes, turn)
            .await;
        match act {
            Some(Act::Tell) => self.trap.reached.notify_one(),
            Some(Act::HoldThenDie) => {
                self.trap.reached.notify_one();
                self.trap.open.notified().await;
                die();
            }
            _ => {}
        }
        saved
    }

    async fn save_event_resetting_inbox(
        &self,
        session_id: Uuid,
        event: &LogEvent,
        resetting: &[Uuid],
        not_before: DateTime<Utc>,
        turn: Option<Uuid>,
    ) -> Result<i64> {
        let act = self.trap.sprung(Spot::ResetsSave);
        if act == Some(Act::HoldBeforeItsReport) {
            let trap = Arc::clone(&self.trap);
            self.sink.wait_before_send_for_test(Box::pin(async move {
                trap.reached.notify_one();
                trap.open.notified().await;
            }));
        }
        let saved = self
            .sink
            .save_event_resetting_inbox(session_id, event, resetting, not_before, turn)
            .await;
        if matches!(act, Some(Act::Tell | Act::HoldBeforeItsReport)) {
            self.trap.reached.notify_one();
        }
        saved
    }

    async fn save_events(
        &self,
        session_id: Uuid,
        events: Vec<RecordedEvent>,
        marking: &[Uuid],
        outcomes: &[String],
        turn: Option<Uuid>,
    ) -> Result<Vec<i64>> {
        let act = self.trap.sprung(Spot::RoundsSave);
        match act {
            Some(Act::WriteThenDie) => {
                self.store
                    .save_events_atomic_carrying(session_id, events, marking, outcomes, turn)
                    .await
                    .expect("the store takes the round");
                die();
            }
            Some(Act::HoldBeforeItsReport) => {
                let trap = Arc::clone(&self.trap);
                self.sink.wait_before_send_for_test(Box::pin(async move {
                    trap.reached.notify_one();
                    trap.open.notified().await;
                }));
            }
            Some(Act::Hold) => {
                self.trap.reached.notify_one();
                self.trap.open.notified().await;
            }
            Some(Act::Refuse) => {
                return Err(MekaError::Database(
                    "the test refuses the round".to_string(),
                ));
            }
            Some(Act::HoldThenRefuse) => {
                self.trap.reached.notify_one();
                self.trap.open.notified().await;
                return Err(MekaError::Database(
                    "the test refuses the round".to_string(),
                ));
            }
            _ => {}
        }
        let saved = self
            .sink
            .save_events(session_id, events, marking, outcomes, turn)
            .await;
        if act == Some(Act::HoldBeforeItsReport) {
            self.trap.reached.notify_one();
        }
        saved
    }

    async fn save_compaction(
        &self,
        session_id: Uuid,
        boundary: &LogEvent,
        kept: &[Message],
        outcomes: &[String],
        turn: Option<Uuid>,
    ) -> Result<meka_store::CompactionRows> {
        self.sink
            .save_compaction(session_id, boundary, kept, outcomes, turn)
            .await
    }

    async fn save_rewind(&self, session_id: Uuid, event: &LogEvent) -> Result<i64> {
        if self.trap.sprung(Spot::RewindsSave) == Some(Act::WriteThenDie) {
            self.store
                .save_rewind(session_id, event)
                .await
                .expect("the store takes the rewind");
            die();
        }
        self.sink.save_rewind(session_id, event).await
    }

    async fn mark_delivered(&self, session_id: Uuid) -> Result<Vec<Uuid>> {
        self.sink.mark_delivered(session_id).await
    }

    async fn stamp_appended_after_rewrite(&self, ids: &[Uuid]) -> Result<()> {
        self.sink.stamp_appended_after_rewrite(ids).await
    }

    async fn reset_pending(&self, ids: &[Uuid], not_before: DateTime<Utc>) -> Result<()> {
        self.sink.reset_pending(ids, not_before).await
    }

    async fn sweep_expired_turns(
        &self,
        session_id: Uuid,
        cutoff: DateTime<Utc>,
    ) -> Result<TurnSweep> {
        self.sink.sweep_expired_turns(session_id, cutoff).await
    }
}

/// A tool that says back what it was given.
pub(crate) struct Echo;

#[async_trait]
impl meka_tools::Tool for Echo {
    fn definition(&self) -> meka_provider::ToolDefinition {
        meka_provider::ToolDefinition {
            name: "echo".to_string(),
            description: "Say it back.".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {"text": {"type": "string"}}
            }),
            ..Default::default()
        }
    }

    fn required_permission(&self) -> Permission {
        Permission::Read
    }

    async fn execute(
        &self,
        input: serde_json::Value,
        _context: meka_tools::ToolContext,
    ) -> Result<meka_tools::ToolOutput> {
        let text = input
            .get("text")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        Ok(meka_tools::ToolOutput::text(text.to_string(), false))
    }
}

pub(crate) fn echo(id: &str, text: &str) -> Vec<MockEvent> {
    call(id, "echo", serde_json::json!({"text": text}))
}

/// A tool that says it was reached, and then runs until its turn is stopped.
struct Waits(Arc<Notify>);

#[async_trait]
impl meka_tools::Tool for Waits {
    fn definition(&self) -> meka_provider::ToolDefinition {
        meka_provider::ToolDefinition {
            name: "wait".to_string(),
            description: "Wait.".to_string(),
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
        context: meka_tools::ToolContext,
    ) -> Result<meka_tools::ToolOutput> {
        self.0.notify_one();
        context.cancellation.cancelled().await;
        Err(MekaError::Interrupted)
    }
}

/// A tool that says it was reached, runs until its turn is stopped, and says it was stopped: what a
/// test keys on when nobody is attached to see the turn end.
struct WaitsToBeStopped {
    reached: Arc<Notify>,
    stopped: Arc<Notify>,
}

#[async_trait]
impl meka_tools::Tool for WaitsToBeStopped {
    fn definition(&self) -> meka_provider::ToolDefinition {
        meka_provider::ToolDefinition {
            name: "wait".to_string(),
            description: "Wait.".to_string(),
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
        context: meka_tools::ToolContext,
    ) -> Result<meka_tools::ToolOutput> {
        self.reached.notify_one();
        context.cancellation.cancelled().await;
        self.stopped.notify_one();
        Err(MekaError::Interrupted)
    }
}

/// A tool any level may call that says it was reached and finishes once it is let go.
pub(crate) struct Gate {
    pub(crate) reached: Arc<Notify>,
    pub(crate) open: Arc<Notify>,
}

#[async_trait]
impl meka_tools::Tool for Gate {
    fn definition(&self) -> meka_provider::ToolDefinition {
        meka_provider::ToolDefinition {
            name: "gate".to_string(),
            description: "Pass.".to_string(),
            parameters: serde_json::json!({"type": "object", "properties": {}}),
            ..Default::default()
        }
    }

    fn required_permission(&self) -> Permission {
        Permission::None
    }

    async fn execute(
        &self,
        _input: serde_json::Value,
        _context: meka_tools::ToolContext,
    ) -> Result<meka_tools::ToolOutput> {
        self.reached.notify_one();
        self.open.notified().await;
        Ok(meka_tools::ToolOutput::text("passed".to_string(), false))
    }
}

// Turns and what is seen of them.

pub(crate) fn says(words: &str) -> NewTurn {
    NewTurn {
        input: TurnInput::words(words.to_string(), Vec::new()).expect("words"),
        origin: TurnOrigin::Person,
        if_unanswered: PromptRetention::Keep,
        held: false,
    }
}

/// A prompt whose turn its caller holds: stopped once nobody has been attached for the grace.
pub(crate) fn holding_on(words: &str) -> NewTurn {
    NewTurn {
        held: true,
        ..says(words)
    }
}

/// A prompt taken back if its turn produces nothing.
fn withdrawing(words: &str) -> NewTurn {
    NewTurn {
        if_unanswered: PromptRetention::Withdraw,
        ..says(words)
    }
}

/// A prompt with an image in it.
fn showing(words: &str) -> NewTurn {
    NewTurn {
        input: TurnInput::words(words.to_string(), vec![ImageSource::Base64 {
            media_type: "image/png".to_string(),
            data: "QUJD".to_string(),
        }])
        .expect("words and an image"),
        ..says(words)
    }
}

/// A round that streams the start of a reply and then holds the rest until `gate`.
fn held(gate: &CancellationToken) -> Vec<MockEvent> {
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

/// A round that holds before anything streams, until `gate`.
pub(crate) fn holding(gate: &CancellationToken) -> Vec<MockEvent> {
    vec![MockEvent::Hold { gate: gate.clone() }]
}

/// Wait until the provider has been sent `count` requests.
pub(crate) async fn requests_reach(provider: &MockProvider, count: usize) {
    within(provider.streams_reach(count)).await;
}

/// Attach with `observer`: the subscription and the snapshot it was handed first.
pub(crate) async fn attach(handle: &SessionHandle, observer: Observer) -> (Subscription, Snapshot) {
    let mut subscription = within(handle.attach(observer)).await.expect("attached");
    let first = within(subscription.next())
        .await
        .expect("the subscription's first event");
    assert_eq!(first.id, None, "the snapshot is said to one observer");
    let Event::Attached(snapshot) = &*first.event else {
        panic!("the first event is the snapshot: {:?}", first.event);
    };
    (subscription, (**snapshot).clone())
}

/// A subscription from now on, its snapshot set aside.
pub(crate) async fn watch(handle: &SessionHandle) -> Subscription {
    attach(handle, Observer::default()).await.0
}

pub(crate) async fn next(subscription: &mut Subscription) -> Published {
    within(subscription.next())
        .await
        .expect("the subscription goes on")
}

/// What the subscription is handed up to the next turn's end, that end included, and the end.
pub(crate) async fn until_ended(subscription: &mut Subscription) -> (Vec<Arc<Event>>, TurnClosing) {
    let mut seen = Vec::new();
    loop {
        let event = next(subscription).await.event;
        if let Event::Turn(TurnEvent::Ended(closing)) = &*event {
            let closing = closing.clone();
            seen.push(event);
            return (seen, closing);
        }
        seen.push(event);
    }
}

/// What the subscription holds now, without waiting.
pub(crate) fn waiting(subscription: &mut Subscription) -> Vec<Arc<Event>> {
    let mut held = Vec::new();
    while let Some(Some(published)) = subscription.next().now_or_never() {
        held.push(published.event);
    }
    held
}

/// The turn an event is of, when it is of one.
fn turn_of(event: &Event) -> Option<Uuid> {
    match event {
        Event::Turn(TurnEvent::Started(opening)) => Some(opening.turn_id),
        Event::Turn(TurnEvent::Ended(closing)) => Some(closing.turn_id),
        Event::Part(part) => part_ref(part).turn_id,
        Event::Recorded(recorded) => recorded.turn_id,
        _ => None,
    }
}

/// Whether `event` says something of a turn: its start or end, a part, a row.
fn of_a_turn(event: &Event) -> bool {
    matches!(event, Event::Turn(_) | Event::Part(_) | Event::Recorded(_))
}

pub(crate) fn is_started(event: &Event) -> bool {
    matches!(event, Event::Turn(TurnEvent::Started(_)))
}

pub(crate) fn is_ended(event: &Event) -> bool {
    matches!(event, Event::Turn(TurnEvent::Ended(_)))
}

async fn row_of(session: &Opened, turn: Uuid) -> Option<meka_base::turn::TurnRecord> {
    session
        .store
        .turn_store()
        .get_turn(session.row.expect("the session's row"), turn)
        .await
        .expect("the turns read")
}

async fn rows(session: &Opened) -> usize {
    match session.row {
        Some(row) => session
            .store
            .turn_store()
            .load_turns_for_test(row)
            .await
            .expect("the turns read")
            .len(),
        None => 0,
    }
}

// The store's clock.

/// A store whose clock follows tokio's counts its calls as work, so a paused clock does not jump
/// to its next timer while the store answers: what makes [`within`] a bound only a deadlock
/// reaches.
#[tokio::test(start_paused = true)]
async fn a_paused_clock_stands_still_while_the_store_answers() {
    let store = store().await;
    let session = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("a session");
    let sleeper = tokio::spawn(tokio::time::sleep(Duration::from_secs(3600)));
    tokio::task::yield_now().await;
    let before = tokio::time::Instant::now();
    store.last_log_row(session).await.expect("the log reads");
    assert_eq!(
        tokio::time::Instant::now(),
        before,
        "the clock stood still while the store answered"
    );
    sleeper.abort();
}

// A start right behind a turn's end.

/// A start called the moment a stopped turn's end is seen is admitted. The stopped turn takes its
/// unanswered prompt back, which the engine writes after its own end: a session that said the
/// turn had ended when the engine did would still be busy here.
#[tokio::test(start_paused = true)]
async fn a_start_called_on_seeing_a_stopped_turns_end_is_admitted() {
    for attempt in 0..20 {
        let gate = CancellationToken::new();
        let session = Setup::new(vec![holding(&gate), text_round("the next turn's reply")])
            .open()
            .await;
        let mut events = watch(&session.handle).await;
        let turn = within(session.handle.start(withdrawing("stop me")))
            .await
            .expect("admitted")
            .turn_id;
        requests_reach(&session.provider, 1).await;
        within(session.handle.stop(None)).await.expect("stopped");
        let (_, ended) = until_ended(&mut events).await;
        assert_eq!(
            (ended.turn_id, ended.ending.status),
            (turn, TurnStatus::Canceled)
        );
        assert!(
            ended.prompt_withdrawn,
            "the engine had its prompt to take back after its own end"
        );
        let next = within(session.handle.start(says("at once"))).await;
        assert!(next.is_ok(), "attempt {attempt}: {next:?}");
        let (_, ended) = until_ended(&mut events).await;
        assert_eq!(ended.ending.status, TurnStatus::Succeeded);
    }
}

/// Two sessions share one slot: a start on the second, called on seeing the first's end, is
/// admitted, since the first gave its slot back before it said it had ended.
#[tokio::test(start_paused = true)]
async fn a_start_on_another_session_called_on_seeing_a_turns_end_finds_its_slot_free() {
    for attempt in 0..20 {
        let gate = CancellationToken::new();
        let slots = Capped::at(1);
        let first = Setup::new(vec![holding(&gate)])
            .slots(slots.clone())
            .open()
            .await;
        let second = Setup::new(vec![text_round("the second's reply")])
            .slots(slots)
            .open()
            .await;
        let mut events = watch(&first.handle).await;
        within(first.handle.start(withdrawing("stop me")))
            .await
            .expect("admitted");
        requests_reach(&first.provider, 1).await;
        within(first.handle.stop(None)).await.expect("stopped");
        until_ended(&mut events).await;
        let next = within(second.handle.start(says("at once"))).await;
        assert!(next.is_ok(), "attempt {attempt}: {next:?}");
    }
}

// Admission.

/// A turn opens on the blocks a host sends, an invocation as it is, and blocks that say nothing are
/// refused as they are built.
#[tokio::test(start_paused = true)]
async fn a_turn_opens_on_an_invocation_sent_as_it_is() {
    let invocation = ContentBlock::Invocation {
        kind: meka_base::conversation::InvocationKind::Skill,
        name: "demo".to_string(),
        directive: "about parsers".to_string(),
        text: "say something brief\n\nabout parsers".to_string(),
    };
    let blank = ContentBlock::Text {
        text: "  ".to_string(),
        provider_fields: None,
    };
    assert!(matches!(
        TurnInput::sent(vec![blank], Vec::new()),
        Err(MekaError::EmptyPrompt)
    ));
    let session = Setup::new(vec![text_round("ok")]).open().await;
    let mut events = watch(&session.handle).await;
    within(session.handle.start(NewTurn {
        input: TurnInput::sent(vec![invocation.clone()], Vec::new()).expect("it says something"),
        ..says("unused")
    }))
    .await
    .expect("admitted");
    until_ended(&mut events).await;
    let request = session.provider.streams().first().expect("asked").clone();
    let opening = request.messages.last().expect("the opening");
    assert_eq!(opening.content.last(), Some(&invocation), "{opening:?}");
}

/// A start while a turn runs is refused as in flight, which is asked before the slots: the cap
/// here would refuse it too. The running turn is the only one announced.
#[tokio::test(start_paused = true)]
async fn a_start_while_a_turn_runs_is_refused_as_in_flight_before_the_cap_is_asked() {
    let gate = CancellationToken::new();
    let session = Setup::new(vec![held(&gate)])
        .slots(Capped::at(1))
        .open()
        .await;
    let mut events = watch(&session.handle).await;
    let turn = within(session.handle.start(says("one")))
        .await
        .expect("admitted")
        .turn_id;
    let refused = within(session.handle.start(says("two"))).await;
    assert!(
        matches!(refused, Err(MekaError::TurnInFlight { .. })),
        "{refused:?}"
    );
    gate.cancel();
    let (seen, ended) = until_ended(&mut events).await;
    assert_eq!(ended.turn_id, turn);
    assert_eq!(
        seen.iter().filter(|event| is_started(event)).count(),
        1,
        "one turn was announced"
    );
    assert_eq!(rows(&session).await, 1, "one turn has a row");
}

/// A start refused by the session's own admission is told to its caller and to nobody else: no
/// event, no row, and the session idle.
async fn assert_told_to_nobody(session: &Opened, events: &mut Subscription) {
    let status = within(session.handle.status()).await.expect("status");
    assert_eq!(status.state, SessionState::Idle);
    assert!(waiting(events).is_empty(), "nothing was published");
    assert_eq!(rows(session).await, 0, "no turn has a row");
    assert!(session.provider.streams().is_empty(), "nothing was sent");
}

#[tokio::test(start_paused = true)]
async fn a_start_while_the_process_leaves_is_refused_and_told_to_nobody() {
    let session = Setup::new(vec![text_round("never")])
        .slots(Arc::new(Leaving))
        .open()
        .await;
    let mut events = watch(&session.handle).await;
    let refused = within(session.handle.start(says("one"))).await;
    assert!(matches!(refused, Err(MekaError::Leaving)), "{refused:?}");
    assert_told_to_nobody(&session, &mut events).await;
}

#[tokio::test(start_paused = true)]
async fn a_start_at_the_cap_is_refused_and_told_to_nobody() {
    let session = Setup::new(vec![text_round("never")])
        .slots(Capped::at(0))
        .open()
        .await;
    let mut events = watch(&session.handle).await;
    let refused = within(session.handle.start(says("one"))).await;
    assert!(
        matches!(refused, Err(MekaError::TooManyTurns { retry_after })
            if retry_after == Duration::from_secs(1)),
        "{refused:?}"
    );
    assert_told_to_nobody(&session, &mut events).await;
}

/// The engine's own admission is the turn's first act: a prompt's image on a profile that reads
/// none is refused there, told to its caller alone, and the session takes the next start.
#[tokio::test(start_paused = true)]
async fn a_start_the_engine_refuses_is_told_to_nobody() {
    let session = Setup::new(vec![text_round("the words alone")])
        .blind()
        .open()
        .await;
    let mut events = watch(&session.handle).await;
    let refused = within(session.handle.start(showing("look"))).await;
    assert!(
        matches!(&refused, Err(MekaError::ProfileReadsNoImages { profile })
            if profile == "test-profile"),
        "{refused:?}"
    );
    assert_told_to_nobody(&session, &mut events).await;
    within(session.handle.start(says("then read this")))
        .await
        .expect("the words alone are admitted");
    let (_, ended) = until_ended(&mut events).await;
    assert_eq!(ended.ending.status, TurnStatus::Succeeded);
}

/// A turn opened on blocks sent as they are carries the images sent with them, into the row of its
/// prompt.
#[tokio::test(start_paused = true)]
async fn a_turn_sent_as_blocks_carries_its_images() {
    let session = Setup::new(vec![text_round("I see it")]).open().await;
    let mut events = watch(&session.handle).await;
    let input = TurnInput::sent(
        vec![ContentBlock::Text {
            text: "look".to_string(),
            provider_fields: None,
        }],
        vec![ImageSource::Base64 {
            media_type: "image/png".to_string(),
            data: "QUJD".to_string(),
        }],
    )
    .expect("blocks and an image");
    within(session.handle.start(NewTurn {
        input,
        ..says("look")
    }))
    .await
    .expect("admitted");
    let (seen, ended) = until_ended(&mut events).await;
    assert_eq!(ended.ending.status, TurnStatus::Succeeded);
    let prompt = seen
        .iter()
        .find_map(|event| match &**event {
            Event::Recorded(Recorded {
                row: Row::Message { body, .. },
                ..
            }) if body.role == Role::User => Some(Arc::clone(body)),
            _ => None,
        })
        .expect("the prompt's row");
    assert!(
        prompt
            .content
            .iter()
            .any(|block| matches!(block, ContentBlock::Image { .. })),
        "{prompt:?}"
    );
}

/// Commands called while the engine admits a turn are served once it has answered, so nobody is
/// shown a turn the engine then refuses: a status and a snapshot called right after the start see
/// the session idle.
#[tokio::test(start_paused = true)]
async fn a_status_called_while_the_engine_admits_a_turn_it_refuses_sees_the_session_idle() {
    let session = Setup::new(vec![text_round("never")]).blind().open().await;
    let start = session.handle.start(showing("look"));
    let status = session.handle.status();
    let attached = session.handle.attach(Observer::default());
    let status = within(status).await.expect("status");
    let mut subscription = within(attached).await.expect("attached");
    assert!(within(start).await.is_err(), "the engine refused it");
    assert_eq!(status.state, SessionState::Idle);
    let first = next(&mut subscription).await;
    let Event::Attached(snapshot) = &*first.event else {
        panic!("the snapshot first: {:?}", first.event);
    };
    assert!(snapshot.turn.is_none());
}

// What a turn publishes, and in what order.

/// `Turn(Started)` is the turn's first event and comes once its row is written; `Turn(Ended)` is
/// its last, and each comes once. Nothing follows the end: the next event, once the session is let
/// go, is `Closed`.
async fn assert_framed(session: &Opened, events: &mut Subscription, turn: Uuid) -> Vec<Arc<Event>> {
    let mut seen = Vec::new();
    loop {
        let event = next(events).await.event;
        if is_started(&event) {
            assert!(
                row_of(session, turn).await.is_some(),
                "the turn's row is written by the time it is announced"
            );
        }
        let ended = is_ended(&event);
        seen.push(event);
        if ended {
            break;
        }
    }
    let of_the_turn: Vec<&Arc<Event>> = seen
        .iter()
        .filter(|event| turn_of(event) == Some(turn))
        .collect();
    assert!(
        of_the_turn.first().is_some_and(|event| is_started(event)),
        "the start comes before anything else of the turn: {seen:?}"
    );
    assert_eq!(seen.iter().filter(|event| is_started(event)).count(), 1);
    assert_eq!(seen.iter().filter(|event| is_ended(event)).count(), 1);
    assert!(waiting(events).is_empty(), "nothing follows the turn's end");
    within(session.handle.release(Undelivered::Stay))
        .await
        .expect("released");
    let last = next(events).await;
    assert!(
        matches!(*last.event, Event::Closed),
        "nothing of the turn follows its end: {:?}",
        last.event
    );
    seen
}

#[tokio::test(start_paused = true)]
async fn a_turn_with_a_tool_round_is_framed_by_its_start_and_its_end() {
    let session = Setup::new(vec![
        tool_round(vec![echo("call-1", "hi")]),
        text_round("done"),
    ])
    .tools(vec![Arc::new(Echo)])
    .open()
    .await;
    let mut events = watch(&session.handle).await;
    let turn = within(session.handle.start(says("echo it")))
        .await
        .expect("admitted")
        .turn_id;
    let seen = assert_framed(&session, &mut events, turn).await;
    assert!(
        seen.iter().any(|event| matches!(&**event,
            Event::Part(PartEvent::Completed { block, .. })
                if matches!(**block, ContentBlock::ToolResult { .. }))),
        "the call's result was published within the turn"
    );
}

/// A reply whose stream failed with a thought and no words has no row: its parts are dropped before
/// its turn's end.
#[tokio::test(start_paused = true)]
async fn a_turn_that_fails_mid_stream_has_its_parts_dropped_before_its_end() {
    let session = Setup::new(vec![vec![
        MockEvent::ThinkingProgress {
            estimated_tokens: Some(3),
        },
        MockEvent::Fail {
            message: "the provider fell over".to_string(),
        },
    ]])
    .open()
    .await;
    let mut events = watch(&session.handle).await;
    let turn = within(session.handle.start(says("go on")))
        .await
        .expect("admitted")
        .turn_id;
    let seen = assert_framed(&session, &mut events, turn).await;
    let dropped = seen
        .iter()
        .position(|event| matches!(**event, Event::Part(PartEvent::Dropped { .. })))
        .expect("the reply's parts are dropped");
    assert!(dropped < seen.len() - 1, "before the end");
    let Some(Event::Turn(TurnEvent::Ended(closing))) = seen.last().map(|event| &**event) else {
        panic!("the end is last");
    };
    assert_eq!(closing.ending.status, TurnStatus::Failed);
    assert!(
        closing.failure.is_some(),
        "the error itself is told live: {closing:?}"
    );
}

/// A stopped turn, which takes its prompt back after the engine's own end.
#[tokio::test(start_paused = true)]
async fn a_stopped_turn_is_framed_by_its_start_and_its_end() {
    let gate = CancellationToken::new();
    let session = Setup::new(vec![holding(&gate)]).open().await;
    let mut events = watch(&session.handle).await;
    let turn = within(session.handle.start(withdrawing("stop me")))
        .await
        .expect("admitted")
        .turn_id;
    requests_reach(&session.provider, 1).await;
    tokio::time::advance(Duration::from_secs(5)).await;
    within(session.handle.stop(Some(turn)))
        .await
        .expect("stopped");
    let seen = assert_framed(&session, &mut events, turn).await;
    let Some(Event::Turn(TurnEvent::Ended(closing))) = seen.last().map(|event| &**event) else {
        panic!("the end is last");
    };
    let Some(Event::Turn(TurnEvent::Started(opening))) = seen.first().map(|event| &**event) else {
        panic!("the start is first");
    };
    assert!(closing.prompt_withdrawn);
    assert!(
        closing.failure.is_none(),
        "a stop is no failure: {closing:?}"
    );
    assert_eq!(
        closing.ended_at,
        session.store.clock().now(),
        "the end is stamped by the clock"
    );
    assert!(closing.ended_at > opening.started_at);
}

// The mailbox.

/// Commands called while the session opens wait, and are served in the order called, not the
/// order awaited.
#[tokio::test(start_paused = true)]
async fn commands_called_while_the_session_opens_are_served_in_the_order_called() {
    let gate = CancellationToken::new();
    let (parts, _store, _provider, _row, _mcp, _reports) =
        Setup::new(vec![holding(&gate)]).parts().await;
    let opening = Arc::new(Notify::new());
    let (handle, _task) = open(None, {
        let opening = Arc::clone(&opening);
        async move {
            opening.notified().await;
            Ok(parts)
        }
    });
    let attached = handle.attach(Observer::default());
    let first = handle.start(says("first"));
    let mut status = handle.status();
    let second = handle.start(says("second"));
    let stop = handle.stop(None);
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    assert!(
        (&mut status).now_or_never().is_none(),
        "nothing is answered before the session has opened"
    );
    opening.notify_one();
    let stopped = within(stop).await.expect("stopped");
    let second = within(second).await;
    let status = within(status).await.expect("status");
    let first = within(first).await.expect("the first start is admitted");
    let mut events = within(attached).await.expect("attached");
    assert_eq!(
        stopped.turn,
        Some(first.turn_id),
        "the stop found the first"
    );
    assert!(
        matches!(second, Err(MekaError::TurnInFlight { .. })),
        "{second:?}"
    );
    assert_eq!(
        status.state,
        SessionState::Busy(Work::Turn {
            turn_id: first.turn_id,
            source: TurnSource::Client,
        })
    );
    let (_, ended) = until_ended(&mut events).await;
    assert_eq!(
        (ended.turn_id, ended.ending.status),
        (first.turn_id, TurnStatus::Canceled)
    );
}

/// A stop called right after a start, neither awaited, finds the start ahead of it and stops that
/// turn. The round holds, so the stop alone ends the turn: whether the request has gone out by the
/// time the stop is served is a race of the turn's task with the session's.
#[tokio::test(start_paused = true)]
async fn a_stop_called_right_after_a_start_stops_that_turn() {
    let session = Setup::new(vec![holding(&CancellationToken::new())])
        .open()
        .await;
    let mut events = watch(&session.handle).await;
    let start = session.handle.start(says("stop me"));
    let stop = session.handle.stop(None);
    let stopped = within(stop).await.expect("stopped");
    let admitted = within(start).await.expect("admitted");
    assert_eq!(stopped.turn, Some(admitted.turn_id));
    let (_, ended) = until_ended(&mut events).await;
    assert_eq!(
        (ended.ending.status, ended.ending.reason),
        (TurnStatus::Canceled, Some(CancelReason::Client))
    );
}

// Stops.

#[tokio::test(start_paused = true)]
async fn a_stop_during_the_request_ends_the_turn_as_canceled() {
    let gate = CancellationToken::new();
    let session = Setup::new(vec![holding(&gate), text_round("after")])
        .open()
        .await;
    let mut events = watch(&session.handle).await;
    let turn = within(session.handle.start(says("one")))
        .await
        .expect("admitted")
        .turn_id;
    requests_reach(&session.provider, 1).await;
    let stopped = within(session.handle.stop(Some(turn)))
        .await
        .expect("stopped");
    assert_eq!(stopped.turn, Some(turn));
    let (_, ended) = until_ended(&mut events).await;
    assert_eq!(
        (ended.ending.status, ended.ending.reason),
        (TurnStatus::Canceled, Some(CancelReason::Client))
    );
    let row = row_of(&session, turn).await.expect("the row");
    assert_eq!(row.status, Some(TurnStatus::Canceled));
    let status = within(session.handle.status()).await.expect("status");
    assert_eq!(status.state, SessionState::Idle);
}

#[tokio::test(start_paused = true)]
async fn a_stop_during_a_tool_round_ends_the_turn_as_canceled() {
    let reached = Arc::new(Notify::new());
    let session = Setup::new(vec![
        tool_round(vec![call("call-1", "wait", serde_json::json!({}))]),
        text_round("never"),
    ])
    .tools(vec![Arc::new(Waits(Arc::clone(&reached)))])
    .open()
    .await;
    let mut events = watch(&session.handle).await;
    let turn = within(session.handle.start(says("wait")))
        .await
        .expect("admitted")
        .turn_id;
    within(reached.notified()).await;
    within(session.handle.stop(None)).await.expect("stopped");
    let (_, ended) = until_ended(&mut events).await;
    assert_eq!(
        (ended.turn_id, ended.ending.status, ended.ending.reason),
        (turn, TurnStatus::Canceled, Some(CancelReason::Client))
    );
    let row = row_of(&session, turn).await.expect("the row");
    assert_eq!(row.status, Some(TurnStatus::Canceled));
}

/// A stop that names another turn than the one running is refused; one that names a turn when
/// none runs finds nothing running.
#[tokio::test(start_paused = true)]
async fn a_stop_naming_another_turn_is_refused_and_one_naming_a_turn_when_none_runs_is_not() {
    let gate = CancellationToken::new();
    let session = Setup::new(vec![held(&gate)]).open().await;
    let elsewhere = Uuid::new_v4();
    let idle = within(session.handle.stop(Some(elsewhere)))
        .await
        .expect("nothing was running");
    assert_eq!(idle.turn, None);
    let turn = within(session.handle.start(says("one")))
        .await
        .expect("admitted")
        .turn_id;
    let refused = within(session.handle.stop(Some(elsewhere))).await;
    assert!(
        matches!(refused, Err(MekaError::TurnMismatch { named, running })
            if named == elsewhere && running == turn),
        "{refused:?}"
    );
}

/// A stop carries its reason to the turn, and the first reason given is the one kept: a running
/// turn's row has none yet, and a second stop, which reaches the turn while a tool that waits out
/// the stop holds it running, does not change why its end and its row say it was stopped. A stop
/// sent as a turn is started is served once the engine has admitted the turn, since the session
/// reads no command while it waits for that answer: it takes the same path as this one.
#[tokio::test(start_paused = true)]
async fn a_cancel_carries_its_reason_to_the_turn() {
    let (reached, open) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let session = Setup::new(vec![
        tool_round(vec![call("call-1", "gate", serde_json::json!({}))]),
        text_round("never asked"),
    ])
    .tools(vec![Arc::new(Gate {
        reached: Arc::clone(&reached),
        open: Arc::clone(&open),
    })])
    .open()
    .await;
    let mut events = watch(&session.handle).await;
    let turn = within(session.handle.start(says("one")))
        .await
        .expect("admitted")
        .turn_id;
    within(reached.notified()).await;
    let running = row_of(&session, turn).await.expect("the row");
    assert_eq!(running.reason, None, "a running turn has no reason yet");
    let first = within(session.handle.stop_for(None, CancelReason::ServerShutdown))
        .await
        .expect("stopped");
    assert_eq!(first.turn, Some(turn));
    let second = within(session.handle.stop(None)).await.expect("stopped");
    assert_eq!(
        second.turn,
        Some(turn),
        "the second stop reaches the turn still running"
    );
    open.notify_one();
    let (_, ended) = until_ended(&mut events).await;
    assert_eq!(
        (ended.turn_id, ended.ending.status, ended.ending.reason),
        (
            turn,
            TurnStatus::Canceled,
            Some(CancelReason::ServerShutdown)
        ),
        "a second stop does not rewrite why"
    );
    let row = row_of(&session, turn).await.expect("the row");
    assert_eq!(
        (row.status, row.reason),
        (
            Some(TurnStatus::Canceled),
            Some(CancelReason::ServerShutdown)
        )
    );
}

// A turn whose task dies.

/// A turn whose task is aborted mid-request, after a round that finished, has one end, as failed;
/// its row is closed with what that round spent, and the next turn runs on the conversation read
/// again from the store.
#[tokio::test(start_paused = true)]
async fn a_turn_whose_task_is_aborted_ends_once_and_the_next_runs_on_the_conversation_read_again() {
    let gate = CancellationToken::new();
    let mut finished = vec![MockEvent::Usage { input_tokens: 120 }];
    finished.extend(tool_round(vec![echo("call-1", "hi")]));
    let session = Setup::new(vec![
        finished,
        held(&gate),
        text_round("on the conversation read again"),
    ])
    .tools(vec![Arc::new(Echo)])
    .open()
    .await;
    let mut events = watch(&session.handle).await;
    let turn = within(session.handle.start(says("run it")))
        .await
        .expect("admitted")
        .turn_id;
    requests_reach(&session.provider, 2).await;
    session.handle.abort_turn_for_test();
    let (seen, ended) = until_ended(&mut events).await;
    assert_eq!(
        (ended.turn_id, ended.ending.status),
        (turn, TurnStatus::Failed)
    );
    assert_eq!(ended.ending.usage.input_tokens, 120);
    assert!(
        matches!(ended.failure.as_deref(),
            Some(MekaError::Internal(failure)) if failure == TASK_DIED),
        "the death is told live, in one fixed sentence: {:?}",
        ended.failure
    );
    assert_eq!(seen.iter().filter(|event| is_ended(event)).count(), 1);
    let row = row_of(&session, turn).await.expect("the row");
    assert_eq!(
        (row.status, row.usage.input_tokens, row.ended_at.is_some()),
        (Some(TurnStatus::Failed), 120, true)
    );
    within(session.handle.start(says("go on")))
        .await
        .expect("the next turn is admitted");
    let (_, ended) = until_ended(&mut events).await;
    assert_eq!(ended.ending.status, TurnStatus::Succeeded);
    let request = session
        .provider
        .streams()
        .last()
        .expect("asked")
        .messages
        .clone();
    assert_eq!(
        request.len(),
        4,
        "the first prompt, its round, and the next prompt: {request:?}"
    );
}

/// A turn that was stopped and whose task then died on its own, the session not having given up on
/// it, is a dead turn like any other: failed, since nothing says the stop is what ended it.
#[tokio::test(start_paused = true)]
async fn a_stopped_turn_whose_task_dies_on_its_own_ends_as_failed() {
    let session = Setup::new(vec![vec![MockEvent::Stall { ms: 60_000 }]])
        .open()
        .await;
    let mut events = watch(&session.handle).await;
    let turn = within(session.handle.start(says("stall")))
        .await
        .expect("admitted")
        .turn_id;
    requests_reach(&session.provider, 1).await;
    within(session.handle.stop(Some(turn)))
        .await
        .expect("stopped");
    session.handle.abort_turn_for_test();
    let (_, ended) = until_ended(&mut events).await;
    assert_eq!(
        (ended.turn_id, ended.ending.status),
        (turn, TurnStatus::Failed)
    );
    let row = row_of(&session, turn).await.expect("the row");
    assert_eq!((row.status, row.reason), (Some(TurnStatus::Failed), None));
}

/// A turn whose task dies once its row is written, before the engine announces it, has a row: it
/// is announced, its start answered with its id, and it ends as failed with its row closed.
#[tokio::test(start_paused = true)]
async fn a_turn_whose_task_dies_between_its_row_and_its_start_has_both_events_and_a_closed_row() {
    let session = Setup::new(vec![text_round("after")])
        .trapped(Trap::at(Spot::TurnsRow, Act::Die))
        .open()
        .await;
    let mut events = watch(&session.handle).await;
    let turn = within(session.handle.start(says("one")))
        .await
        .expect("a turn with a row is admitted")
        .turn_id;
    let (seen, ended) = until_ended(&mut events).await;
    assert!(
        seen.iter()
            .find(|event| turn_of(event) == Some(turn))
            .is_some_and(|event| is_started(event)),
        "the turn's start comes first of it: {seen:?}"
    );
    assert_eq!(
        (ended.turn_id, ended.ending.status),
        (turn, TurnStatus::Failed)
    );
    let row = row_of(&session, turn).await.expect("the row");
    assert_eq!(row.status, Some(TurnStatus::Failed));
    within(session.handle.start(says("again")))
        .await
        .expect("the next turn is admitted");
    let (_, ended) = until_ended(&mut events).await;
    assert_eq!(ended.ending.status, TurnStatus::Succeeded);
}

/// A turn whose task dies before its row is begun was never admitted: the start is refused with
/// the failure, nothing is published, and the session takes the next start.
#[tokio::test(start_paused = true)]
async fn a_turn_whose_task_dies_before_its_row_is_a_refusal_told_to_nobody() {
    let session = Setup::new(vec![text_round("after")])
        .unwritten()
        .trapped(Trap::at(Spot::SessionsRow, Act::Die))
        .open()
        .await;
    let mut events = watch(&session.handle).await;
    let refused = within(session.handle.start(says("one"))).await;
    assert!(
        matches!(&refused, Err(MekaError::Internal(failure)) if failure == TASK_DIED),
        "one fixed sentence, nothing of how the task died: {refused:?}"
    );
    let status = within(session.handle.status()).await.expect("status");
    assert_eq!(status.state, SessionState::Idle);
    assert!(status.record.row.is_none(), "no row was written");
    let published = waiting(&mut events);
    assert!(
        !published.iter().any(|event| of_a_turn(event)),
        "nothing of a turn was published: {published:?}"
    );
    within(session.handle.start(says("again")))
        .await
        .expect("the next turn is admitted");
    let (seen, ended) = until_ended(&mut events).await;
    assert_eq!(ended.ending.status, TurnStatus::Succeeded);
    assert!(
        seen.iter()
            .any(|event| matches!(**event, Event::Session(_))),
        "its row was written then"
    );
}

// The channel.

/// A turn that sends more reports than the sink's channel holds is served, and so is a command
/// called while it streams.
#[tokio::test(start_paused = true)]
async fn a_turn_sending_more_reports_than_the_channel_holds_is_served_while_a_command_waits() {
    let mut words: Vec<MockEvent> = (0..64)
        .map(|word| MockEvent::Text {
            text: format!("{word} "),
        })
        .collect();
    words.push(MockEvent::MessageEnd {
        stop_reason: MockStopReason::EndTurn,
    });
    let session = Setup::new(vec![words]).holding(4).open().await;
    let mut events = watch(&session.handle).await;
    within(session.handle.start(says("talk")))
        .await
        .expect("admitted");
    within(session.handle.status()).await.expect("a status");
    let (seen, ended) = until_ended(&mut events).await;
    assert_eq!(ended.ending.status, TurnStatus::Succeeded);
    let deltas = seen
        .iter()
        .filter(|event| {
            matches!(
                ***event,
                Event::Part(PartEvent::Delta {
                    delta: PartDelta::Text(_),
                    ..
                })
            )
        })
        .count();
    assert_eq!(deltas, 64, "every word was published");
}

/// The settle of a dead turn writes and emits through the sink, whose channel is full: it runs
/// off the session's task, which goes on reading the channel.
#[tokio::test(start_paused = true)]
async fn the_settle_of_a_dead_turn_runs_with_the_channel_full() {
    let gate = CancellationToken::new();
    let session = Setup::new(vec![held(&gate)]).holding(1).open().await;
    let mut events = watch(&session.handle).await;
    within(session.handle.start(says("one")))
        .await
        .expect("admitted");
    requests_reach(&session.provider, 1).await;
    session.handle.abort_turn_for_test();
    let (_, ended) = until_ended(&mut events).await;
    assert_eq!(ended.ending.status, TurnStatus::Failed);
}

// Observers.

/// The first event of a subscription is the snapshot, also ahead of what is replayed to an
/// observer that resumes after an event.
#[tokio::test(start_paused = true)]
async fn the_first_event_of_a_subscription_is_the_snapshot() {
    let session = Setup::new(vec![text_round("hello")]).open().await;
    let (mut early, snapshot) = attach(&session.handle, Observer::default()).await;
    assert_eq!(snapshot.session.id(), session.row);
    within(session.handle.start(says("hi")))
        .await
        .expect("admitted");
    let started = next(&mut early).await;
    assert!(is_started(&started.event));
    until_ended(&mut early).await;
    let (_, snapshot) = attach(&session.handle, Observer {
        reads_from: ReadFrom::After(started.id.expect("numbered")),
        ..Observer::default()
    })
    .await;
    assert!(snapshot.last_turn.is_some(), "the snapshot holds the end");
}

/// An observer that resumes after an event is handed what followed it, in order, then live
/// events.
#[tokio::test(start_paused = true)]
async fn an_observer_resuming_after_an_event_is_handed_what_followed_it() {
    let session = Setup::new(vec![text_round("hello there")]).open().await;
    let mut early = watch(&session.handle).await;
    within(session.handle.start(says("hi")))
        .await
        .expect("admitted");
    let mut ids = Vec::new();
    loop {
        let published = next(&mut early).await;
        let ended = is_ended(&published.event);
        ids.push(published.id);
        if ended {
            break;
        }
    }
    let after = ids.first().copied().flatten();
    let (mut late, snapshot) = attach(&session.handle, Observer {
        reads_from: ReadFrom::After(after.expect("numbered")),
        ..Observer::default()
    })
    .await;
    assert_eq!(Some(snapshot.event), ids.last().copied().flatten());
    let replayed: Vec<Option<EventId>> =
        std::iter::from_fn(|| late.next().now_or_never().flatten())
            .map(|published| published.id)
            .collect();
    let followed: Vec<Option<EventId>> = ids
        .iter()
        .skip(1)
        .copied()
        .filter(Option::is_some)
        .collect();
    assert_eq!(replayed, followed, "what followed the event, in order");
}

/// A late joiner draws the turn in flight from its snapshot: its opening, its opening message, and
/// the reply so far, each part's words joined; the live parts continue it.
#[tokio::test(start_paused = true)]
async fn a_late_joiner_draws_the_turn_in_flight_from_its_snapshot() {
    let gate = CancellationToken::new();
    let session = Setup::new(vec![vec![
        MockEvent::Text {
            text: "one ".to_string(),
        },
        MockEvent::Text {
            text: "two ".to_string(),
        },
        MockEvent::Hold { gate: gate.clone() },
        MockEvent::Text {
            text: "three".to_string(),
        },
        MockEvent::MessageEnd {
            stop_reason: MockStopReason::EndTurn,
        },
    ]])
    .open()
    .await;
    let mut early = watch(&session.handle).await;
    let turn = within(session.handle.start(says("count")))
        .await
        .expect("admitted")
        .turn_id;
    let mut seen = Vec::new();
    loop {
        let event = next(&mut early).await.event;
        let second = matches!(&*event,
            Event::Part(PartEvent::Delta { delta: PartDelta::Text(text), .. }) if text == "two ");
        seen.push(event);
        if second {
            break;
        }
    }
    let (mut late, snapshot) = attach(&session.handle, Observer::default()).await;
    let in_flight = snapshot.turn.expect("a turn is in flight");
    let Some(Event::Turn(TurnEvent::Started(opening))) = seen.first().map(|event| &**event) else {
        panic!("the start first: {seen:?}");
    };
    assert_eq!(in_flight.opening.turn_id, opening.turn_id);
    assert_eq!(in_flight.opening.started_at, opening.started_at);
    let message = in_flight.message.expect("the opening message").event;
    let Row::Message { body, .. } = &message.row else {
        panic!("a message: {message:?}");
    };
    assert!(body.text_paragraphs().contains("count"), "{body:?}");
    assert_eq!(message.turn_id, Some(turn));
    assert!(
        matches!(in_flight.reply.as_slice(), [
            PartEvent::Started { kind: PartKind::Text, .. },
            PartEvent::Delta { delta: PartDelta::Text(words), .. },
        ] if words == "one two "),
        "the reply so far, its words joined: {:?}",
        in_flight.reply
    );
    gate.cancel();
    let (live, ended) = until_ended(&mut late).await;
    assert_eq!(ended.ending.status, TurnStatus::Succeeded);
    let more: String = live
        .iter()
        .filter_map(|event| match &**event {
            Event::Part(PartEvent::Delta {
                delta: PartDelta::Text(text),
                ..
            }) => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(more, "three", "the live parts continue the snapshot's");
}

/// A snapshot names the id each of its numbered events was published with: the turn in flight's
/// opening message, and the last turn's end, so a host can tell whether a reader resuming after an
/// id already has them.
#[tokio::test(start_paused = true)]
async fn a_snapshot_names_the_ids_of_the_last_end_and_of_the_opening_message() {
    let gate = CancellationToken::new();
    let session = Setup::new(vec![held(&gate)]).open().await;
    let mut early = watch(&session.handle).await;
    within(session.handle.start(says("count")))
        .await
        .expect("admitted");
    let opening = loop {
        let published = next(&mut early).await;
        if matches!(&*published.event, Event::Recorded(recorded)
            if matches!(&recorded.row, Row::Message { body, .. } if body.role == Role::User))
        {
            break published.id.expect("numbered");
        }
    };
    // Something numbered after it, so the id the snapshot names is no later one's.
    seen_until(&mut early, |event| matches!(event, Event::Part(_))).await;
    let (_, snapshot) = attach(&session.handle, Observer::default()).await;
    let message = snapshot
        .turn
        .and_then(|in_flight| in_flight.message)
        .expect("the opening message");
    assert_eq!(message.id, opening);
    assert!(snapshot.event > opening, "published after it");

    gate.cancel();
    let ended = loop {
        let published = next(&mut early).await;
        if is_ended(&published.event) {
            break published.id.expect("numbered");
        }
    };
    let (_, snapshot) = attach(&session.handle, Observer::default()).await;
    assert_eq!(snapshot.last_turn.expect("its end").id, ended);
}

/// Run `turn` to its end on a session that fails its request, then let the session go and open it
/// again, later, as a process does: the end as it was published, the id the turn's start was
/// published with, and the snapshot of an observer of the session opened again that resumes after
/// that start.
async fn reopened_after_a_failed_turn(turn: NewTurn) -> (TurnClosing, EventId, Snapshot) {
    let first = Setup::new(vec![vec![MockEvent::Fail {
        message: "no".to_string(),
    }]])
    .open()
    .await;
    let row = first.row.expect("the row");
    let mut events = watch(&first.handle).await;
    within(first.handle.start(turn)).await.expect("admitted");
    let started = loop {
        let published = next(&mut events).await;
        if is_started(&published.event) {
            break published.id.expect("numbered");
        }
    };
    let (_, ended) = until_ended(&mut events).await;
    within(first.handle.release(Undelivered::Stay))
        .await
        .expect("released");
    tokio::time::advance(Duration::from_secs(1)).await;
    let again = Setup::new(Vec::new())
        .reopened(&first.store, row)
        .open()
        .await;
    let (_, snapshot) = attach(&again.handle, Observer {
        reads_from: ReadFrom::After(started),
        ..Observer::default()
    })
    .await;
    (ended, started, snapshot)
}

/// A session opened again hands over how its last turn ended, as its row records it, to an
/// observer that missed that end before the session was let go: under an id past the one the
/// observer resumes after and at or before the snapshot's, so a host hands it over, and saying
/// whether the context still holds the turn's prompt.
#[tokio::test(start_paused = true)]
async fn a_session_opened_again_hands_over_its_last_turn_s_end() {
    for (turn, withdrawn) in [(says("kept"), false), (withdrawing("taken back"), true)] {
        let (ended, started, snapshot) = reopened_after_a_failed_turn(turn).await;
        assert_eq!(ended.prompt_withdrawn, withdrawn, "{ended:?}");
        let last = snapshot.last_turn.expect("the last turn's end");
        assert_eq!(
            (last.event.turn_id, &last.event.ending, last.event.source),
            (ended.turn_id, &ended.ending, ended.source)
        );
        assert_eq!(last.event.prompt_withdrawn, withdrawn, "{last:?}");
        assert!(
            started < last.id && last.id <= snapshot.event,
            "{started:?} < {:?} <= {:?}",
            last.id,
            snapshot.event
        );
    }
}

/// A turn that compacts ahead of its opening writes rows of its own before its prompt: the
/// snapshot's opening message is the prompt.
#[tokio::test(start_paused = true)]
async fn the_snapshot_of_a_turn_that_compacted_ahead_of_its_opening_names_its_prompt() {
    let gate = CancellationToken::new();
    let seed = (0..4)
        .flat_map(|round| {
            [
                Message::user(format!("question {round}")),
                Message::assistant_text(format!("answer {round}")),
            ]
        })
        .collect();
    let session = Setup::new(vec![text_round("the summary"), held(&gate)])
        .seeded(seed)
        .compacting_at(170_000)
        .open()
        .await;
    let mut early = watch(&session.handle).await;
    let turn = within(session.handle.start(says("the prompt itself")))
        .await
        .expect("admitted")
        .turn_id;
    let mut seen = Vec::new();
    loop {
        let event = next(&mut early).await.event;
        let streaming = matches!(&*event, Event::Part(PartEvent::Delta { .. }));
        seen.push(event);
        if streaming {
            break;
        }
    }
    assert!(
        seen.iter().any(|event| matches!(&**event,
            Event::Recorded(Recorded { row: Row::Compaction { .. }, turn_id, .. })
                if *turn_id == Some(turn))),
        "the turn compacted ahead of its opening: {seen:?}"
    );
    let (_, snapshot) = attach(&session.handle, Observer::default()).await;
    let message = snapshot
        .turn
        .and_then(|in_flight| in_flight.message)
        .expect("the opening message")
        .event;
    let Row::Message { body, .. } = &message.row else {
        panic!("a message: {message:?}");
    };
    assert!(
        body.text_paragraphs().contains("the prompt itself"),
        "the prompt, not a copy: {body:?}"
    );
}

/// A release while a turn runs stops it and sees it to its end: meanwhile the session is closing
/// and starts nothing; `Closed` is the last event, after the end of the turn it stopped.
#[tokio::test(start_paused = true)]
async fn closed_is_the_last_event_of_a_subscription_on_a_release() {
    let gate = CancellationToken::new();
    let session = Setup::new(vec![held(&gate)]).open().await;
    let mut events = watch(&session.handle).await;
    let turn = within(session.handle.start(says("one")))
        .await
        .expect("admitted")
        .turn_id;
    requests_reach(&session.provider, 1).await;
    let release = session.handle.release(Undelivered::Stay);
    let status = within(session.handle.status()).await.expect("status");
    assert_eq!(status.state, SessionState::Closing);
    let refused = within(session.handle.start(says("two"))).await;
    assert!(
        matches!(refused, Err(MekaError::SessionClosed)),
        "{refused:?}"
    );
    let again = session.handle.release(Undelivered::Stay);
    within(release).await.expect("released");
    within(again)
        .await
        .expect("a release while closing is answered too");
    let (_, ended) = until_ended(&mut events).await;
    assert_eq!(
        (ended.turn_id, ended.ending.status),
        (turn, TurnStatus::Canceled)
    );
    let last = next(&mut events).await;
    assert!(matches!(*last.event, Event::Closed), "{:?}", last.event);
    assert!(within(events.next()).await.is_none(), "nothing after it");
    let after = within(session.handle.status()).await;
    assert!(matches!(after, Err(MekaError::SessionClosed)), "{after:?}");
    let gone = within(session.handle.release(Undelivered::Stay)).await;
    assert!(
        matches!(gone, Ok(Released { .. })),
        "a release is never refused: {gone:?}"
    );
}

/// Dropping every handle does not end the session: the turn ends and its observer is told, and
/// the session then waits on what is left without spinning, so a paused clock can move.
#[tokio::test(start_paused = true)]
async fn every_handle_dropped_mid_turn_leaves_the_turn_to_end_and_its_observer_told() {
    let gate = CancellationToken::new();
    let session = Setup::new(vec![vec![
        MockEvent::Text {
            text: "partial".to_string(),
        },
        MockEvent::Hold { gate: gate.clone() },
        MockEvent::MessageEnd {
            stop_reason: MockStopReason::EndTurn,
        },
    ]])
    .open()
    .await;
    let mut events = watch(&session.handle).await;
    within(session.handle.start(says("one")))
        .await
        .expect("admitted");
    requests_reach(&session.provider, 1).await;
    let Opened { handle, .. } = session;
    drop(handle);
    gate.cancel();
    let (_, ended) = until_ended(&mut events).await;
    assert_eq!(ended.ending.status, TurnStatus::Succeeded);
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(waiting(&mut events).is_empty());
}

/// The sink is told to keep reasoning shown while an attached observer shows it, and no longer
/// once that observer has gone.
#[tokio::test(start_paused = true)]
async fn the_sink_shows_reasoning_while_an_observer_that_shows_it_is_attached() {
    let session = Setup::new(Vec::new()).open().await;
    let plain = watch(&session.handle).await;
    assert!(!session.shows_reasoning.load(Ordering::SeqCst));
    let (showing, _) = attach(&session.handle, Observer {
        shows_reasoning: true,
        ..Observer::default()
    })
    .await;
    assert!(session.shows_reasoning.load(Ordering::SeqCst));
    drop(showing);
    within(session.handle.status()).await.expect("status");
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    assert!(
        !session.shows_reasoning.load(Ordering::SeqCst),
        "the observer that showed it left"
    );
    drop(plain);
}

async fn break_reads(store: &Store) {
    store
        .run_sql_for_test("ALTER TABLE messages RENAME TO messages_moved")
        .await;
}

async fn restore_reads(store: &Store) {
    store
        .run_sql_for_test("ALTER TABLE messages_moved RENAME TO messages")
        .await;
}

/// A conversation that could not be read again after its turn's task died is read by the next
/// turn's task, first: a start while the store still refuses is answered with the store's error and
/// leaves the session idle, and the next runs on the conversation read then.
#[tokio::test(start_paused = true)]
async fn a_conversation_the_settle_could_not_read_is_read_first_by_the_next_turn() {
    let gate = CancellationToken::new();
    let session = Setup::new(vec![
        held(&gate),
        text_round("on the conversation read at last"),
    ])
    .open()
    .await;
    let mut events = watch(&session.handle).await;
    within(session.handle.start(says("one")))
        .await
        .expect("admitted");
    requests_reach(&session.provider, 1).await;
    break_reads(&session.store).await;
    session.handle.abort_turn_for_test();
    let (_, ended) = until_ended(&mut events).await;
    assert_eq!(ended.ending.status, TurnStatus::Failed);
    let refused = within(session.handle.start(says("two"))).await;
    assert!(
        matches!(refused, Err(MekaError::Database(_))),
        "{refused:?}"
    );
    // Restored first: a status reads the row, which reads the log.
    restore_reads(&session.store).await;
    let status = within(session.handle.status()).await.expect("status");
    assert_eq!(status.state, SessionState::Idle);
    within(session.handle.start(says("three")))
        .await
        .expect("admitted");
    let (_, ended) = until_ended(&mut events).await;
    assert_eq!(ended.ending.status, TurnStatus::Succeeded);
    let request = session
        .provider
        .streams()
        .last()
        .expect("asked")
        .messages
        .clone();
    assert_eq!(
        request.len(),
        2,
        "the first prompt, read from the store, and this one: {request:?}"
    );
}

// The turn's end, the snapshot, and the turns that die in odd places.

/// An interrupt for the session, as a peer sends one: written to the store, and told to the
/// session as the process's read for turns in flight tells it, since the engine learns of an
/// interrupt from its session alone.
async fn interrupt(session: &Opened) {
    let enqueued = session
        .store
        .inbox_store()
        .enqueue(
            meka_store::inbox::NewInboxItem::from_parts(
                session.row.expect("the row"),
                meka_base::conversation::InboxClass::Interrupt,
                Some("test".to_string()),
                "stop and read this",
            )
            .expect("an item"),
        )
        .await
        .expect("enqueued");
    session.handle.interrupts_waiting(vec![enqueued.id]);
}

/// What the subscription is handed up to the first event `until` is true of, that one included.
async fn seen_until(
    subscription: &mut Subscription,
    until: impl Fn(&Event) -> bool,
) -> Vec<Arc<Event>> {
    let mut seen = Vec::new();
    loop {
        let event = next(subscription).await.event;
        let done = until(&event);
        seen.push(event);
        if done {
            return seen;
        }
    }
}

/// A text part's delta saying `words`.
fn says_words(event: &Event, words: &str) -> bool {
    matches!(event,
        Event::Part(PartEvent::Delta { delta: PartDelta::Text(text), .. }) if text == words)
}

/// The rows of `row`'s session that history shows, by position.
async fn shown(store: &Store, row: Uuid) -> Vec<RowPosition> {
    crate::history::history(
        store,
        row,
        crate::history::HistoryEdge::After(RowPosition(0)),
        1000,
    )
    .await
    .expect("history reads")
    .entries
    .iter()
    .map(|entry| entry.position)
    .collect()
}

fn positions(seen: &[Arc<Event>]) -> Vec<RowPosition> {
    seen.iter()
        .filter_map(|event| match &**event {
            Event::Recorded(recorded) => Some(recorded.position),
            _ => None,
        })
        .collect()
}

#[tokio::test(start_paused = true)]
async fn a_turns_end_names_the_logs_end() {
    let session = Setup::new(vec![text_round("hello")]).open().await;
    let mut events = watch(&session.handle).await;
    within(session.handle.start(says("hi")))
        .await
        .expect("admitted");
    let (_, ended) = until_ended(&mut events).await;
    let end = session
        .store
        .last_log_row(session.row.expect("the row"))
        .await
        .expect("the log reads")
        .expect("rows");
    assert_eq!(ended.position, RowPosition(end));
}

#[tokio::test(start_paused = true)]
async fn a_turns_end_carries_what_the_provider_said_of_its_stop() {
    let session = Setup::new(vec![vec![
        MockEvent::Explanation {
            text: "Safeguards flagged this message.".to_string(),
        },
        MockEvent::MessageEnd {
            stop_reason: MockStopReason::Refusal,
        },
    ]])
    .open()
    .await;
    let mut events = watch(&session.handle).await;
    within(session.handle.start(says("do the thing")))
        .await
        .expect("admitted");
    let (_, ended) = until_ended(&mut events).await;
    assert_eq!(
        ended.explanation.as_deref(),
        Some("Safeguards flagged this message.")
    );
}

/// An observer that attaches mid-turn reads history up to its snapshot's position and is handed,
/// as events, exactly the rows above it: every row once.
#[tokio::test(start_paused = true)]
async fn the_snapshots_position_parts_history_from_the_rows_handed_as_events() {
    let gate = CancellationToken::new();
    let session = Setup::new(vec![text_round("first"), held(&gate)])
        .open()
        .await;
    let row = session.row.expect("the row");
    let mut early = watch(&session.handle).await;
    within(session.handle.start(says("one")))
        .await
        .expect("admitted");
    until_ended(&mut early).await;
    within(session.handle.start(says("two")))
        .await
        .expect("admitted");
    seen_until(&mut early, |event| says_words(event, "partial")).await;
    let (mut late, snapshot) = attach(&session.handle, Observer::default()).await;
    let drawn: Vec<RowPosition> = shown(&session.store, row)
        .await
        .into_iter()
        .filter(|position| *position <= snapshot.position)
        .collect();
    gate.cancel();
    let (live, _) = until_ended(&mut late).await;
    let handed = positions(&live);
    assert!(
        !drawn.is_empty() && !handed.is_empty(),
        "{drawn:?} {handed:?}"
    );
    let mut both = drawn;
    both.extend(handed);
    assert_eq!(
        both,
        shown(&session.store, row).await,
        "every row once: from history up to the position, as an event above it"
    );
}

/// A late joiner in a turn's second round is told nothing of the first's parts: their rows hold
/// them.
#[tokio::test(start_paused = true)]
async fn a_row_takes_its_parts_out_of_the_snapshot() {
    let gate = CancellationToken::new();
    let session = Setup::new(vec![tool_round(vec![echo("call-1", "hi")]), held(&gate)])
        .tools(vec![Arc::new(Echo)])
        .open()
        .await;
    let mut early = watch(&session.handle).await;
    within(session.handle.start(says("echo it")))
        .await
        .expect("admitted");
    seen_until(&mut early, |event| says_words(event, "partial")).await;
    let (_, snapshot) = attach(&session.handle, Observer::default()).await;
    let reply = snapshot.turn.expect("a turn in flight").reply;
    assert!(
        matches!(reply.as_slice(), [
            PartEvent::Started { kind: PartKind::Text, .. },
            PartEvent::Delta { delta: PartDelta::Text(words), .. },
        ] if words == "partial"),
        "the second round's reply alone: {reply:?}"
    );
}

/// A session opened before its row is written keeps the record its first turn announces.
#[tokio::test(start_paused = true)]
async fn the_sessions_record_is_kept_once_its_row_is_announced() {
    let session = Setup::new(vec![text_round("hello")])
        .unwritten()
        .open()
        .await;
    assert_eq!(session.handle.id(), None);
    let mut events = watch(&session.handle).await;
    within(session.handle.start(says("hi")))
        .await
        .expect("admitted");
    until_ended(&mut events).await;
    let status = within(session.handle.status()).await.expect("status");
    let id = status.record.id().expect("the record its row announced");
    assert_eq!(session.handle.id(), Some(id));
    let (_, snapshot) = attach(&session.handle, Observer::default()).await;
    assert_eq!(snapshot.session.id(), Some(id));
}

/// The snapshot holds the checklist as last published.
#[tokio::test(start_paused = true)]
async fn the_snapshot_holds_the_last_checklist_published() {
    let adding = meka_agent::testing::checklist_call_round(
        "add-1",
        "checklist_add",
        serde_json::json!({"items": ["finish the report"]}),
    );
    let session = Setup::new(vec![adding, text_round("done")])
        .checklist()
        .open()
        .await;
    let mut events = watch(&session.handle).await;
    within(session.handle.start(says("plan it")))
        .await
        .expect("admitted");
    let (seen, _) = until_ended(&mut events).await;
    let checklist = seen
        .iter()
        .rev()
        .find_map(|event| match &**event {
            Event::Checklist(items) => Some(items.clone()),
            _ => None,
        })
        .expect("the checklist was published");
    assert_eq!(checklist.len(), 1, "{checklist:?}");
    let (_, snapshot) = attach(&session.handle, Observer::default()).await;
    assert_eq!(snapshot.checklist, checklist);
}

/// An interrupt that joins the prompt takes its row back: the snapshot's opening message is the
/// message it joined.
#[tokio::test(start_paused = true)]
async fn a_join_hands_the_opening_messages_place_to_the_message_it_joined() {
    let first = CancellationToken::new();
    let second = CancellationToken::new();
    let session = Setup::new(vec![holding(&first), held(&second)])
        .open()
        .await;
    let mut early = watch(&session.handle).await;
    within(session.handle.start(says("start")))
        .await
        .expect("admitted");
    requests_reach(&session.provider, 1).await;
    interrupt(&session).await;
    let seen = seen_until(&mut early, |event| says_words(event, "partial")).await;
    let joined = seen
        .iter()
        .skip_while(|event| {
            !matches!(
                &***event,
                Event::Recorded(Recorded {
                    row: Row::Join { .. },
                    ..
                })
            )
        })
        .find_map(|event| match &**event {
            Event::Recorded(recorded) if matches!(&recorded.row, Row::Message { .. }) => {
                Some(recorded.position)
            }
            _ => None,
        })
        .expect("the prompt was joined");
    let (_, snapshot) = attach(&session.handle, Observer::default()).await;
    let message = snapshot
        .turn
        .and_then(|in_flight| in_flight.message)
        .expect("the opening message")
        .event;
    assert_eq!(message.position, joined, "the message the join made");
}

/// A stop while a dead turn's settle runs answers the turn that was running: it is in flight
/// until its end is published.
#[tokio::test(start_paused = true)]
async fn a_stop_while_a_dead_turn_is_settled_answers_that_turn() {
    let gate = CancellationToken::new();
    let trap = Trap::at(Spot::RowsClose, Act::Hold);
    let session = Setup::new(vec![held(&gate)])
        .trapped(Arc::clone(&trap))
        .open()
        .await;
    let mut events = watch(&session.handle).await;
    let turn = within(session.handle.start(says("one")))
        .await
        .expect("admitted")
        .turn_id;
    requests_reach(&session.provider, 1).await;
    session.handle.abort_turn_for_test();
    within(trap.reached.notified()).await;
    let stopped = within(session.handle.stop(None)).await.expect("stopped");
    assert_eq!(stopped.turn, Some(turn));
    trap.open.notify_one();
    let (_, ended) = until_ended(&mut events).await;
    assert_eq!(
        (ended.turn_id, ended.ending.status),
        (turn, TurnStatus::Failed)
    );
}

/// A turn whose row the store refused is announced all the same, from the ledger's opening.
#[tokio::test(start_paused = true)]
async fn a_turn_whose_row_the_store_refused_is_announced_from_its_ledger() {
    let session = Setup::new(vec![text_round("hello")])
        .trapped(Trap::at(Spot::TurnsRow, Act::Refuse))
        .open()
        .await;
    let mut events = watch(&session.handle).await;
    let turn = within(session.handle.start(says("hi")))
        .await
        .expect("admitted")
        .turn_id;
    let (seen, ended) = until_ended(&mut events).await;
    let Some(Event::Turn(TurnEvent::Started(opening))) = seen.first().map(|event| &**event) else {
        panic!("the start first: {seen:?}");
    };
    assert_eq!(
        (opening.turn_id, opening.source, opening.permission),
        (turn, TurnSource::Client, Permission::Read)
    );
    assert_eq!(ended.ending.status, TurnStatus::Succeeded);
    assert_eq!(rows(&session).await, 0, "the store has no row for it");
}

/// A turn that dies once its row is written, whose settle dies too, ends once as failed, and the
/// next start is admitted on the conversation read then.
#[tokio::test(start_paused = true)]
async fn a_dead_turn_whose_settle_dies_too_ends_once_and_the_next_is_admitted() {
    let session = Setup::new(vec![text_round("after")])
        .trapped(Trap::all(&[
            (Spot::TurnsRow, Act::Die),
            (Spot::RowsClose, Act::Die),
        ]))
        .open()
        .await;
    let mut events = watch(&session.handle).await;
    let turn = within(session.handle.start(says("one")))
        .await
        .expect("a turn with a row is admitted")
        .turn_id;
    let (seen, ended) = until_ended(&mut events).await;
    assert_eq!(
        (ended.turn_id, ended.ending.status),
        (turn, TurnStatus::Failed)
    );
    assert_eq!(seen.iter().filter(|event| is_started(event)).count(), 1);
    within(session.handle.start(says("again")))
        .await
        .expect("the next turn is admitted");
    let (_, ended) = until_ended(&mut events).await;
    assert_eq!(ended.ending.status, TurnStatus::Succeeded);
}

/// The snapshot of a reasoning part that got estimates and words in turn holds one of each.
#[tokio::test(start_paused = true)]
async fn a_reasoning_parts_estimates_and_words_are_each_kept_once() {
    let gate = CancellationToken::new();
    let session = Setup::new(vec![vec![
        MockEvent::ThinkingProgress {
            estimated_tokens: Some(1),
        },
        MockEvent::ThinkingDelta {
            text: "a".to_string(),
        },
        MockEvent::ThinkingProgress {
            estimated_tokens: Some(2),
        },
        MockEvent::ThinkingDelta {
            text: "b".to_string(),
        },
        MockEvent::Hold { gate: gate.clone() },
        MockEvent::ThinkingComplete { opaque: None },
        MockEvent::Text {
            text: "done".to_string(),
        },
        MockEvent::MessageEnd {
            stop_reason: MockStopReason::EndTurn,
        },
    ]])
    .open()
    .await;
    let mut early = watch(&session.handle).await;
    within(session.handle.start(says("think")))
        .await
        .expect("admitted");
    seen_until(&mut early, |event| {
        matches!(event,
            Event::Part(PartEvent::Delta { delta: PartDelta::Reasoning(text), .. }) if text == "b")
    })
    .await;
    let (_, snapshot) = attach(&session.handle, Observer::default()).await;
    let reply = snapshot.turn.expect("a turn in flight").reply;
    let deltas: Vec<&PartDelta> = reply
        .iter()
        .filter_map(|event| match event {
            PartEvent::Delta { delta, .. } => Some(delta),
            _ => None,
        })
        .collect();
    assert_eq!(
        deltas,
        vec![
            &PartDelta::ReasoningEstimate(Some(2)),
            &PartDelta::Reasoning("ab".to_string())
        ],
        "{reply:?}"
    );
}

/// A turn whose task dies inside a round's save, after the store took it and before its report
/// came: the row is published before the turn's end, and nothing of the dead turn after it.
#[tokio::test(start_paused = true)]
async fn a_row_a_dead_turn_left_unreported_is_published_before_its_end() {
    let session = Setup::new(vec![
        text_round("the reply the store took"),
        text_round("the next reply"),
    ])
    .trapped(Trap::at(Spot::RoundsSave, Act::WriteThenDie))
    .open()
    .await;
    let mut events = watch(&session.handle).await;
    let turn = within(session.handle.start(says("one")))
        .await
        .expect("admitted")
        .turn_id;
    let (seen, ended) = until_ended(&mut events).await;
    assert_eq!(ended.ending.status, TurnStatus::Failed);
    assert!(
        seen.iter().any(|event| matches!(&**event,
            Event::Recorded(Recorded { row: Row::Message { body, .. }, turn_id, .. })
                if *turn_id == Some(turn)
                    && body.role == meka_base::conversation::Role::Assistant)),
        "the reply's row is published before the turn's end: {seen:?}"
    );
    within(session.handle.start(says("two")))
        .await
        .expect("admitted");
    let (next_seen, _) = until_ended(&mut events).await;
    assert!(
        !next_seen.iter().any(
            |event| matches!(&**event, Event::Recorded(recorded) if recorded.turn_id == Some(turn))
        ),
        "nothing of the dead turn is published in the next: {next_seen:?}"
    );
}

/// A call nothing will run has its parts dropped while its turn goes on: a snapshot taken after
/// holds nothing of it.
#[tokio::test(start_paused = true)]
async fn a_dropped_part_leaves_the_snapshot() {
    let first = CancellationToken::new();
    let second = CancellationToken::new();
    let session = Setup::new(vec![
        vec![
            MockEvent::ToolUseStart {
                id: "call-1".to_string(),
                name: "echo".to_string(),
            },
            MockEvent::ToolUseEnd {
                input: serde_json::json!({"text": "never"}),
            },
            MockEvent::Hold { gate: first },
        ],
        held(&second),
    ])
    .tools(vec![Arc::new(Echo)])
    .open()
    .await;
    let mut early = watch(&session.handle).await;
    within(session.handle.start(says("go")))
        .await
        .expect("admitted");
    requests_reach(&session.provider, 1).await;
    interrupt(&session).await;
    let seen = seen_until(&mut early, |event| says_words(event, "partial")).await;
    let dropped: Vec<PartRef> = seen
        .iter()
        .filter_map(|event| match **event {
            Event::Part(PartEvent::Dropped { part }) => Some(part),
            _ => None,
        })
        .collect();
    assert!(
        !dropped.is_empty(),
        "the call's parts were dropped: {seen:?}"
    );
    let (_, snapshot) = attach(&session.handle, Observer::default()).await;
    let reply = snapshot.turn.expect("a turn in flight").reply;
    assert!(
        reply
            .iter()
            .all(|event| !dropped.contains(&part_ref(event))),
        "nothing of a dropped part: {reply:?}"
    );
}

// Settings.

/// The records published since the subscription was last read.
fn records(seen: &[Arc<Event>]) -> Vec<SessionRecord> {
    seen.iter()
        .filter_map(|event| match &**event {
            Event::Session(record) => Some((**record).clone()),
            _ => None,
        })
        .collect()
}

/// Have the store refuse every write of a session's row.
async fn refuse_session_writes(store: &Store) {
    store
        .run_sql_for_test(
            "CREATE TRIGGER refuse_session_writes BEFORE UPDATE ON sessions \
             BEGIN SELECT RAISE(ABORT, 'refused by the test'); END",
        )
        .await;
}

async fn stored_row(session: &Opened) -> meka_store::SessionSummary {
    session
        .store
        .session_info(session.row.expect("the session's row"))
        .await
        .expect("the row reads")
        .expect("the row is there")
}

/// Each change that may come any time is written to the row before it is answered and published,
/// the record both carry is the row as the store has it after the write, and what a turn reads of
/// it holds it. The profile, the project and the directory are the test of the idle settings'.
#[tokio::test(start_paused = true)]
async fn each_change_is_answered_and_published_with_the_row_as_written() {
    let session = Setup::new(Vec::new()).open().await;
    let mut events = watch(&session.handle).await;
    type Holds = fn(&meka_store::SessionSummary) -> bool;
    let changes: [(SettingChange, Holds); 4] = [
        (SettingChange::Level(Permission::Workspace), |row| {
            row.permission == Some(Permission::Workspace)
        }),
        (SettingChange::Approvals(true), |row| row.approvals),
        (SettingChange::Title(Some("named".to_string())), |row| {
            row.title == "named"
        }),
        (SettingChange::Pinned(true), |row| row.pinned_at.is_some()),
    ];
    for (change, holds) in changes {
        let record = within(session.handle.set(change.clone()))
            .await
            .expect("set");
        assert!(
            record.row.as_ref().is_some_and(holds),
            "answered with it written: {change:?}: {record:?}"
        );
        let published = records(&waiting(&mut events));
        assert!(
            matches!(published.as_slice(), [record] if record.row.as_ref().is_some_and(holds)),
            "one change, one event, with it written: {change:?}: {published:?}"
        );
        assert!(holds(&stored_row(&session).await), "{change:?}");
    }
    let held = within(session.handle.status())
        .await
        .expect("status")
        .record
        .settings;
    assert_eq!(
        (
            held.level,
            held.approvals,
            held.title.as_deref(),
            held.pinned
        ),
        (Permission::Workspace, true, Some("named"), true)
    );
    let cell = &session.agent.cells().permission;
    assert_eq!(
        (cell.get(), cell.approvals()),
        (Permission::Workspace, true)
    );
}

/// A level changed while a turn runs is what the turn's next call is judged by.
#[tokio::test(start_paused = true)]
async fn a_level_set_mid_turn_is_what_the_next_tool_call_is_judged_by() {
    let reached = Arc::new(Notify::new());
    let open = Arc::new(Notify::new());
    let session = Setup::new(vec![
        tool_round(vec![call("call-1", "gate", serde_json::json!({}))]),
        tool_round(vec![echo("call-2", "said back")]),
        text_round("done"),
    ])
    .tools(vec![
        Arc::new(Gate {
            reached: Arc::clone(&reached),
            open: Arc::clone(&open),
        }),
        Arc::new(Echo),
    ])
    .open()
    .await;
    let mut events = watch(&session.handle).await;
    within(session.handle.start(says("go")))
        .await
        .expect("admitted");
    within(reached.notified()).await;
    let record = within(session.handle.set(SettingChange::Level(Permission::None)))
        .await
        .expect("a level changes any time");
    assert_eq!(record.settings.level, Permission::None);
    open.notify_one();
    let (_, ended) = until_ended(&mut events).await;
    assert_eq!(ended.ending.status, TurnStatus::Succeeded);
    let last = session.provider.streams().last().expect("asked").clone();
    let result = last
        .messages
        .iter()
        .flat_map(|message| &message.content)
        .find_map(|block| match block {
            ContentBlock::ToolResult {
                tool_use_id,
                is_error,
                content,
                ..
            } if tool_use_id == "call-2" => Some((*is_error, format!("{content:?}"))),
            _ => None,
        })
        .expect("the second call's result");
    assert!(
        result.0 && !result.1.contains("said back"),
        "the call is refused at the new level: {result:?}"
    );
}

/// The profile, the project and the directory are refused while a turn runs, and nothing of them
/// moves.
#[tokio::test(start_paused = true)]
async fn a_when_idle_setting_mid_turn_is_refused_as_in_flight_and_changes_nothing() {
    let gate = CancellationToken::new();
    let session = Setup::new(vec![held(&gate)]).open().await;
    session.store.add_project("work").await.expect("a project");
    let directory = tempfile::tempdir().expect("a directory");
    let mut events = watch(&session.handle).await;
    within(session.handle.start(says("go")))
        .await
        .expect("admitted");
    for change in [
        SettingChange::Profile("other-profile".to_string()),
        SettingChange::Project(Some("work".to_string())),
        SettingChange::Directory(directory.path().to_path_buf()),
    ] {
        let refused = within(session.handle.set(change.clone())).await;
        assert!(
            matches!(refused, Err(MekaError::TurnInFlight { .. })),
            "{change:?}: {refused:?}"
        );
    }
    gate.cancel();
    let (seen, _) = until_ended(&mut events).await;
    // The one record is the title the first prompt gave the session.
    assert!(
        records(&seen).iter().all(|record| {
            record.settings.profile == "test-profile" && record.settings.project.is_none()
        }),
        "nothing of a refused change was published: {seen:?}"
    );
    assert_eq!(session.agent.profile(), "test-profile");
    assert_eq!(session.agent.project(), None);
    assert_ne!(session.agent.cells().cwd.get(), directory.path());
    let row = stored_row(&session).await;
    assert_eq!(
        (row.profile.as_str(), row.project.as_str()),
        ("test-profile", "")
    );
    let status = within(session.handle.status()).await.expect("status");
    assert_eq!(status.record.settings.profile, "test-profile");
}

/// While no turn runs, the profile, the project and the directory move what a turn reads and the
/// row, and the record says so.
#[tokio::test(start_paused = true)]
async fn the_settings_changed_while_idle_reach_what_a_turn_reads_and_the_row() {
    let session = Setup::new(Vec::new()).open().await;
    session.store.add_project("work").await.expect("a project");
    let directory = tempfile::tempdir().expect("a directory");
    within(
        session
            .handle
            .set(SettingChange::Profile("other-profile".to_string())),
    )
    .await
    .expect("the profile");
    within(
        session
            .handle
            .set(SettingChange::Project(Some("work".to_string()))),
    )
    .await
    .expect("the project");
    let record = within(
        session
            .handle
            .set(SettingChange::Directory(directory.path().to_path_buf())),
    )
    .await
    .expect("the directory");
    assert_eq!(session.agent.profile(), "other-profile");
    assert_eq!(session.agent.project().as_deref(), Some("work"));
    assert_eq!(session.agent.cells().cwd.get(), record.settings.directory);
    let row = record.row.expect("the row");
    assert_eq!(
        (row.profile.as_str(), row.project.as_str(), row.cwd),
        (
            "other-profile",
            "work",
            Some(record.settings.directory.clone())
        )
    );
    assert_eq!(
        (
            record.settings.profile.as_str(),
            record.settings.project.as_deref()
        ),
        ("other-profile", Some("work"))
    );
}

/// A write the store refuses is a refused change: answered with the store's error, nothing a turn
/// reads moved, the session holds what it held, and nothing is published.
#[tokio::test(start_paused = true)]
async fn a_failed_write_answers_the_stores_error_and_applies_and_publishes_nothing() {
    let session = Setup::new(Vec::new()).open().await;
    let mut events = watch(&session.handle).await;
    refuse_session_writes(&session.store).await;
    let refused = within(
        session
            .handle
            .set(SettingChange::Level(Permission::Workspace)),
    )
    .await;
    assert!(
        matches!(refused, Err(MekaError::Database(_))),
        "{refused:?}"
    );
    assert_eq!(session.agent.cells().permission.get(), Permission::Read);
    let status = within(session.handle.status()).await.expect("status");
    assert_eq!(status.record.settings.level, Permission::Read);
    assert!(records(&waiting(&mut events)).is_empty());
}

/// A change to what the session already holds is answered with the record and writes and
/// publishes nothing: a store that would refuse the write is never asked.
#[tokio::test(start_paused = true)]
async fn a_change_to_the_value_held_writes_and_publishes_nothing() {
    let session = Setup::new(Vec::new()).open().await;
    let mut events = watch(&session.handle).await;
    refuse_session_writes(&session.store).await;
    let record = within(session.handle.set(SettingChange::Level(Permission::Read)))
        .await
        .expect("answered, nothing written");
    assert_eq!(record.settings.level, Permission::Read);
    assert!(records(&waiting(&mut events)).is_empty());
}

/// A change to a value the session holds is written, applied and told all the same where its row
/// records another: the row is what the session's next turn, its next opening and every other
/// process read, and a session can hold a profile, a level or a directory its row does not record.
#[tokio::test(start_paused = true)]
async fn a_change_to_the_value_held_is_written_where_the_row_records_another() {
    let session = Setup::new(Vec::new()).open().await;
    let elsewhere = tempfile::tempdir().expect("a directory");
    let held = within(session.handle.status())
        .await
        .expect("status")
        .record
        .settings;
    // The directory in its canonical spelling, which a change to it takes, and changed first, so
    // every record after it holds that spelling: the fixture's is the temporary directory as the
    // environment spells it, which on some hosts is a short name.
    let held = SessionSettings {
        directory: meka_base::workspace::canonical_for_test(&held.directory),
        ..held
    };
    written_elsewhere(&session, meka_store::SessionPatch {
        profile: Some("other-profile".to_string()),
        permission: Some(Permission::Workspace),
        cwd: Some(elsewhere.path().to_path_buf()),
        ..Default::default()
    })
    .await;
    let mut events = watch(&session.handle).await;
    type Holds = fn(&meka_store::SessionSummary, &SessionSettings) -> bool;
    let changes: [(SettingChange, Holds); 3] = [
        (
            SettingChange::Directory(held.directory.clone()),
            |row, held| row.cwd.as_ref() == Some(&held.directory),
        ),
        (SettingChange::Profile(held.profile.clone()), |row, held| {
            row.profile == held.profile
        }),
        (SettingChange::Level(held.level), |row, held| {
            row.permission == Some(held.level)
        }),
    ];
    for (change, holds) in changes {
        let record = within(session.handle.set(change.clone()))
            .await
            .unwrap_or_else(|refused| panic!("{change:?}: {refused}"));
        assert_eq!(record.settings, held, "{change:?}");
        assert!(
            holds(&stored_row(&session).await, &held),
            "{change:?} is written to the row"
        );
        assert_eq!(
            records(&waiting(&mut events)).len(),
            1,
            "{change:?} is told once"
        );
    }
}

/// Write `patch` to the row of `session` as another process writes a label: without the
/// session's lock, while this one holds it.
async fn written_elsewhere(session: &Opened, patch: meka_store::SessionPatch) {
    session
        .store
        .update_session(session.row.expect("the session's row"), patch)
        .await
        .expect("written");
}

/// A pin another process set on the session held here is taken off by the holder's unpin: a
/// label is the row's, so a change of one is compared with the row's.
#[tokio::test(start_paused = true)]
async fn the_holder_takes_off_a_pin_another_process_set() {
    let session = Setup::new(Vec::new()).open().await;
    written_elsewhere(&session, meka_store::SessionPatch {
        pinned: Some(true),
        ..Default::default()
    })
    .await;
    let record = within(session.handle.set(SettingChange::Pinned(false)))
        .await
        .expect("unpinned");
    assert!(!record.settings.pinned);
    assert!(
        stored_row(&session).await.pinned_at.is_none(),
        "the row is unpinned"
    );
}

/// A title another process set on the session held here is replaced by the holder's setting the
/// title it last held again, and taken off by the holder's clearing a title it never held.
#[tokio::test(start_paused = true)]
async fn the_holder_sets_its_title_over_one_another_process_set() {
    let session = Setup::new(Vec::new()).open().await;
    within(
        session
            .handle
            .set(SettingChange::Title(Some("Mine".to_string()))),
    )
    .await
    .expect("titled");
    let theirs = || meka_store::SessionPatch {
        title: Some(Some("Theirs".to_string())),
        ..Default::default()
    };
    written_elsewhere(&session, theirs()).await;
    let record = within(
        session
            .handle
            .set(SettingChange::Title(Some("Mine".to_string()))),
    )
    .await
    .expect("titled again");
    assert_eq!(record.settings.title.as_deref(), Some("Mine"));
    assert_eq!(stored_row(&session).await.title, "Mine");
    within(session.handle.set(SettingChange::Title(None)))
        .await
        .expect("cleared");
    written_elsewhere(&session, theirs()).await;
    let record = within(session.handle.set(SettingChange::Title(None)))
        .await
        .expect("cleared again");
    assert_eq!(record.settings.title, None);
    assert!(
        !stored_row(&session).await.title_set,
        "the title is cleared"
    );
}

/// A change whose write lands is made, though the row cannot be read after it: what a turn reads
/// and what the session holds move with the row, and the change is answered with no row.
#[tokio::test(start_paused = true)]
async fn a_change_whose_row_cannot_be_read_after_its_write_is_made() {
    let session = Setup::new(Vec::new()).open().await;
    // The write lands, and leaves the row unreadable.
    session
        .store
        .run_sql_for_test(
            "CREATE TRIGGER unreadable AFTER UPDATE OF permission ON sessions \
             BEGIN UPDATE sessions SET approvals = 'unreadable' WHERE id = NEW.id; END",
        )
        .await;
    let record = within(
        session
            .handle
            .set(SettingChange::Level(Permission::Workspace)),
    )
    .await
    .expect("made");
    assert_eq!(record.settings.level, Permission::Workspace);
    assert!(record.row.is_none(), "{record:?}");
    session
        .store
        .run_sql_for_test("DROP TRIGGER unreadable; UPDATE sessions SET approvals = 0")
        .await;
    assert_eq!(
        stored_row(&session).await.permission,
        Some(Permission::Workspace)
    );
    assert_eq!(
        session.agent.cells().permission.get(),
        Permission::Workspace
    );
    let status = within(session.handle.status()).await.expect("status");
    assert_eq!(status.record.settings.level, Permission::Workspace);
}

/// A change whose row could not be read after its write went out as a record with no row, which
/// the process stream tells nobody; the session reads the row again until it reads, and then tells
/// the record with it, on its own stream and on the process's.
#[tokio::test(start_paused = true)]
async fn a_change_whose_row_could_not_be_read_is_told_again_with_its_row_once_it_reads() {
    let session = Setup::new(Vec::new()).open().await;
    let mut events = watch(&session.handle).await;
    let mut process = session.stream.subscribe(ReadFrom::Now);
    let shared = |process: &mut ProcessSubscription| {
        let mut records = Vec::new();
        while let Some(Some(published)) = process.next().now_or_never() {
            if let ProcessEvent::Session(record) = &*published.event {
                records.push((**record).clone());
            }
        }
        records
    };
    session
        .store
        .run_sql_for_test(
            "CREATE TRIGGER unreadable AFTER UPDATE OF permission ON sessions \
             BEGIN UPDATE sessions SET approvals = 'unreadable' WHERE id = NEW.id; END",
        )
        .await;
    within(
        session
            .handle
            .set(SettingChange::Level(Permission::Workspace)),
    )
    .await
    .expect("made");
    let told = records(&waiting(&mut events));
    assert!(
        matches!(told.as_slice(), [record] if record.row.is_none()),
        "{told:?}"
    );
    assert!(
        shared(&mut process).is_empty(),
        "no row, so nothing to tell"
    );

    // Read again while it still cannot be read, more than once, and nothing is told.
    tokio::time::sleep(ROW_READ_AGAIN * 3).await;
    assert!(records(&waiting(&mut events)).is_empty());
    session
        .store
        .run_sql_for_test("DROP TRIGGER unreadable; UPDATE sessions SET approvals = 0")
        .await;
    let again = next(&mut events).await.event;
    let Event::Session(record) = &*again else {
        panic!("the record, told again: {again:?}");
    };
    assert_eq!(record.settings.level, Permission::Workspace);
    assert_eq!(
        record.row.as_ref().and_then(|row| row.permission),
        Some(Permission::Workspace),
        "with its row: {record:?}"
    );
    let told = shared(&mut process);
    assert!(
        matches!(told.as_slice(), [record] if record.settings.level == Permission::Workspace),
        "told on the process stream once the row reads: {told:?}"
    );
    // Told once: nothing is owed any more.
    tokio::time::sleep(ROW_READ_AGAIN * 3).await;
    assert!(records(&waiting(&mut events)).is_empty());
}

/// A record told with its row while one is owed says what the owed one would: the session tells
/// no second record for the change whose row could not be read.
#[tokio::test(start_paused = true)]
async fn a_record_told_with_its_row_settles_the_one_a_change_owed() {
    let session = Setup::new(Vec::new()).open().await;
    let mut events = watch(&session.handle).await;
    session
        .store
        .run_sql_for_test(
            "CREATE TRIGGER unreadable AFTER UPDATE OF permission ON sessions \
             BEGIN UPDATE sessions SET approvals = 'unreadable' WHERE id = NEW.id; END",
        )
        .await;
    within(
        session
            .handle
            .set(SettingChange::Level(Permission::Workspace)),
    )
    .await
    .expect("made");
    session
        .store
        .run_sql_for_test("DROP TRIGGER unreadable; UPDATE sessions SET approvals = 0")
        .await;
    let pinned = within(session.handle.set(SettingChange::Pinned(true)))
        .await
        .expect("pinned");
    assert!(pinned.row.is_some(), "{pinned:?}");
    let told = records(&waiting(&mut events));
    assert!(
        matches!(told.as_slice(), [without, with] if without.row.is_none() && with.row.is_some()),
        "{told:?}"
    );
    tokio::time::sleep(ROW_READ_AGAIN * 3).await;
    let told = records(&waiting(&mut events));
    assert!(told.is_empty(), "nothing is owed any more: {told:?}");
}

/// The profiles an installation serves, which a test serves again: under other names, or reading
/// images or not.
struct Served {
    configured: ResolvedProfile,
    names: std::sync::Mutex<Vec<String>>,
    vision: AtomicBool,
}

impl Served {
    fn serves(&self, name: &str) -> bool {
        meka_base::sync::lock(&self.names)
            .iter()
            .any(|known| known == name)
    }
}

#[async_trait]
impl Profiles for Served {
    async fn resolve(&self, name: &str) -> Result<ResolvedProfile> {
        if !self.serves(name) {
            return Err(MekaError::ProfileNotConfigured {
                name: name.to_string(),
                known: meka_base::sync::lock(&self.names).clone(),
            });
        }
        Ok(ResolvedProfile {
            profile: name.to_string(),
            ..self.configured.clone()
        })
    }

    fn fit(&self, name: &str) -> ProfileFit {
        ProfileFit {
            reads_images: self
                .serves(name)
                .then(|| self.vision.load(Ordering::SeqCst)),
        }
    }
}

/// A rename the session took that the process did not serve is told with the record once a later
/// serving serves the name, and what its profile serves is told as it changes from then on: a
/// rename left unserved does not silence the session's records.
#[tokio::test(start_paused = true)]
async fn a_rename_not_served_is_told_once_a_later_serving_serves_its_name() {
    let (mut parts, _store, _provider, row, _mcp, _reports) = Setup::new(Vec::new()).parts().await;
    let served = Arc::new(Served {
        configured: parts.agent.cells().profile.current(),
        names: std::sync::Mutex::new(vec!["test-profile".to_string()]),
        vision: AtomicBool::new(true),
    });
    parts.profiles = Arc::clone(&served) as Arc<dyn Profiles>;
    let handle = open(row, async move { Ok(parts) }).0;
    let mut events = watch(&handle).await;
    handle.renamed(Renaming::Profile {
        from: "test-profile".to_string(),
        to: "renamed".to_string(),
    });
    // The serving after the rename is refused: the old name is what is served still.
    handle.refit();
    within(handle.status()).await.expect("status");
    assert!(
        records(&waiting(&mut events)).is_empty(),
        "nothing is told before the name is served"
    );
    *meka_base::sync::lock(&served.names) = vec!["renamed".to_string()];
    handle.refit();
    within(handle.status()).await.expect("status");
    let told = records(&waiting(&mut events));
    assert!(
        matches!(told.as_slice(), [record] if record.settings.profile == "renamed"),
        "the rename is told once its name is served: {told:?}"
    );
    served.vision.store(false, Ordering::SeqCst);
    handle.refit();
    within(handle.status()).await.expect("status");
    let told = records(&waiting(&mut events));
    assert!(
        matches!(told.as_slice(), [record] if record.profile.reads_images == Some(false)),
        "what its profile serves is told as it changes: {told:?}"
    );
}

/// A session and what its installation serves, on a script of one reply: opened on `Served`, which
/// serves the session's own profile until a test says otherwise.
async fn opened_on_what_is_served() -> (SessionHandle, Store, Uuid, Arc<Served>) {
    let (mut parts, store, _provider, row, _mcp, _reports) =
        Setup::new(vec![text_round("hello")]).parts().await;
    let served = Arc::new(Served {
        configured: parts.agent.cells().profile.current(),
        names: std::sync::Mutex::new(vec!["test-profile".to_string()]),
        vision: AtomicBool::new(true),
    });
    parts.profiles = Arc::clone(&served) as Arc<dyn Profiles>;
    let id = row.expect("a stored session");
    let handle = open(row, async move { Ok(parts) }).0;
    (handle, store, id, served)
}

/// A rename made here moves the row and the session together; while the process has not served
/// the new name, a turn is refused as one whose row another process moved is, by the refusal that
/// names reading the file again, and runs once a serving knows the name.
#[tokio::test(start_paused = true)]
async fn a_turn_on_a_name_a_rename_gave_the_session_is_refused_as_not_served_until_it_is() {
    let (handle, store, id, served) = opened_on_what_is_served().await;
    // The rename's door: the rows moved, the sessions here told, and then its serving refused.
    store
        .update_session(id, SessionPatch {
            profile: Some("renamed".to_string()),
            ..SessionPatch::default()
        })
        .await
        .expect("the row moves");
    handle.renamed(Renaming::Profile {
        from: "test-profile".to_string(),
        to: "renamed".to_string(),
    });
    handle.refit();
    let refused = within(handle.start(says("hello"))).await;
    assert!(
        matches!(&refused, Err(MekaError::ProfileNotServed { name }) if name == "renamed"),
        "{refused:?}"
    );

    *meka_base::sync::lock(&served.names) = vec!["renamed".to_string()];
    handle.refit();
    let mut events = watch(&handle).await;
    within(handle.start(says("hello")))
        .await
        .expect("admitted on the name now served");
    until_ended(&mut events).await;

    // Served once, the name is the session's as any other: lost later, it is not configured.
    meka_base::sync::lock(&served.names).clear();
    let refused = within(handle.start(says("again"))).await;
    assert!(
        matches!(&refused, Err(MekaError::ProfileNotConfigured { name, .. }) if name == "renamed"),
        "{refused:?}"
    );
}

/// A session changed onto another profile holds a name that change resolved, whatever rename it
/// took before: lost later, that profile is refused as not configured.
#[tokio::test(start_paused = true)]
async fn a_session_changed_off_a_name_a_rename_gave_it_holds_no_rename_unserved() {
    let (handle, store, id, served) = opened_on_what_is_served().await;
    meka_base::sync::lock(&served.names).push("other".to_string());
    store
        .update_session(id, SessionPatch {
            profile: Some("renamed".to_string()),
            ..SessionPatch::default()
        })
        .await
        .expect("the row moves");
    handle.renamed(Renaming::Profile {
        from: "test-profile".to_string(),
        to: "renamed".to_string(),
    });
    within(handle.set(SettingChange::Profile("other".to_string())))
        .await
        .expect("changed onto a profile that is served");

    meka_base::sync::lock(&served.names).retain(|name| name != "other");
    let refused = within(handle.start(says("hello"))).await;
    assert!(
        matches!(&refused, Err(MekaError::ProfileNotConfigured { name, .. }) if name == "other"),
        "{refused:?}"
    );
}

/// A rename served with no turn since leaves the session holding a name it saw resolve at that
/// serving: lost later, the profile is refused as not configured, which reading the file again
/// would not change.
#[tokio::test(start_paused = true)]
async fn a_rename_served_with_no_turn_since_leaves_a_lost_profile_refused_as_not_configured() {
    let (handle, store, id, served) = opened_on_what_is_served().await;
    store
        .update_session(id, SessionPatch {
            profile: Some("renamed".to_string()),
            ..SessionPatch::default()
        })
        .await
        .expect("the row moves");
    // The rename's door, served: the sessions here told, the records told, every resident refit.
    handle.renamed(Renaming::Profile {
        from: "test-profile".to_string(),
        to: "renamed".to_string(),
    });
    *meka_base::sync::lock(&served.names) = vec!["renamed".to_string()];
    handle.renames_served();
    handle.refit();
    within(handle.status()).await.expect("status");

    meka_base::sync::lock(&served.names).clear();
    let refused = within(handle.start(says("hello"))).await;
    assert!(
        matches!(&refused, Err(MekaError::ProfileNotConfigured { name, .. }) if name == "renamed"),
        "{refused:?}"
    );
}

/// A project's rename the session took is no rename of its profile: while its record is still
/// owed, a profile the configuration lost is refused as not configured, which reading the file
/// again would not change.
#[tokio::test(start_paused = true)]
async fn a_project_s_rename_not_told_yet_leaves_a_lost_profile_refused_as_not_configured() {
    let (handle, store, _id, served) = opened_on_what_is_served().await;
    store.add_project("work").await.expect("a project");
    within(handle.set(SettingChange::Project(Some("work".to_string()))))
        .await
        .expect("on the project");
    store
        .rename_project("work", "play")
        .await
        .expect("renamed in the store");
    handle.renamed(Renaming::Project {
        from: "work".to_string(),
        to: "play".to_string(),
    });
    meka_base::sync::lock(&served.names).clear();
    let refused = within(handle.start(says("hello"))).await;
    assert!(
        matches!(&refused, Err(MekaError::ProfileNotConfigured { name, .. }) if name == "test-profile"),
        "{refused:?}"
    );
}

/// On a session whose row its first turn writes, a level, a title and a pin set before then are
/// answered and published with a record that has no row; the row the turn writes carries each, and
/// its record is published before the turn's start.
#[tokio::test(start_paused = true)]
async fn settings_set_before_the_row_are_published_without_one_and_written_with_it() {
    let session = Setup::new(vec![text_round("hello")])
        .unwritten()
        .open()
        .await;
    let mut events = watch(&session.handle).await;
    let level = within(
        session
            .handle
            .set(SettingChange::Level(Permission::Workspace)),
    )
    .await
    .expect("the level");
    assert!(level.row.is_none(), "no row yet");
    assert_eq!(level.settings.level, Permission::Workspace);
    let titled = within(
        session
            .handle
            .set(SettingChange::Title(Some("named".to_string()))),
    )
    .await
    .expect("the title");
    assert_eq!(titled.settings.title.as_deref(), Some("named"));
    let pinned = within(session.handle.set(SettingChange::Pinned(true)))
        .await
        .expect("the pin");
    assert!(pinned.settings.pinned);
    let published = records(&waiting(&mut events));
    assert_eq!(published.len(), 3, "{published:?}");
    assert!(published.iter().all(|record| record.row.is_none()));
    within(session.handle.start(says("hi")))
        .await
        .expect("admitted");
    let (seen, _) = until_ended(&mut events).await;
    let announced = seen
        .iter()
        .position(|event| matches!(&**event, Event::Session(record) if record.row.is_some()))
        .expect("the row is announced");
    let started = seen
        .iter()
        .position(|event| is_started(event))
        .expect("started");
    assert!(announced < started, "the row ahead of the turn: {seen:?}");
    let Event::Session(record) = &*seen[announced] else {
        panic!("a record");
    };
    let row = record.row.as_ref().expect("the row");
    assert_eq!(
        (row.permission, row.title.as_str(), row.pinned_at.is_some()),
        (Some(Permission::Workspace), "named", true)
    );
    assert_eq!(session.handle.id(), Some(row.id));
}

/// On a session whose row its first turn writes, a directory set before then is held and answered
/// with a record that has no row, and no row is written for it: not one of its own, and not another
/// session's on the same store, which a store shared with other processes has plenty of.
#[tokio::test(start_paused = true)]
async fn a_cd_before_the_first_turn_writes_nobody_elses_row() {
    let session = Setup::new(Vec::new()).unwritten().open().await;
    let bystander = session
        .store
        .create_session(
            Some(std::path::PathBuf::from("/its/own/place")),
            "p".to_string(),
        )
        .await
        .expect("a bystander");
    let directory = tempfile::tempdir().expect("a directory");
    let record = within(
        session
            .handle
            .set(SettingChange::Directory(directory.path().to_path_buf())),
    )
    .await
    .expect("the directory");
    assert!(record.row.is_none(), "no row yet");
    // As Meka records it, which resolves a temporary directory that is a symlink, as macOS's is.
    let held = meka_base::workspace::canonical_for_test(directory.path());
    assert_eq!(
        (session.agent.cells().cwd.get(), record.settings.directory),
        (held.clone(), held),
        "the change is held"
    );
    let (listed, _) = session
        .store
        .list_sessions(10, None, &meka_store::SessionFilter::default())
        .await
        .expect("listed");
    assert_eq!(
        listed.iter().map(|row| row.id).collect::<Vec<_>>(),
        [bystander],
        "no row is written"
    );
    let untouched = session
        .store
        .session_info(bystander)
        .await
        .expect("read the row")
        .and_then(|info| info.cwd);
    assert_eq!(
        untouched,
        Some(std::path::PathBuf::from("/its/own/place")),
        "a directory set with no row of its own leaves every other row alone",
    );
}

/// A status and a snapshot hold the row as the store has it when they are answered, a change
/// another writer made included.
#[tokio::test(start_paused = true)]
async fn the_record_in_a_status_and_a_snapshot_holds_the_row_as_the_store_has_it() {
    let session = Setup::new(Vec::new()).open().await;
    session
        .store
        .update_session(session.row.expect("the row"), meka_store::SessionPatch {
            title: Some(Some("from elsewhere".to_string())),
            ..meka_store::SessionPatch::default()
        })
        .await
        .expect("written");
    let status = within(session.handle.status()).await.expect("status");
    assert_eq!(
        status.record.row.map(|row| row.title),
        Some("from elsewhere".to_string())
    );
    let (_, snapshot) = attach(&session.handle, Observer::default()).await;
    assert_eq!(
        snapshot.session.row.map(|row| row.title),
        Some("from elsewhere".to_string())
    );
}

/// The store titles an untitled session by its first prompt once that row is written: one record
/// is published after it, and none in the turns after.
#[tokio::test(start_paused = true)]
async fn the_derived_title_is_published_once_after_the_first_prompts_row() {
    let session = Setup::new(vec![text_round("one"), text_round("two")])
        .open()
        .await;
    let mut events = watch(&session.handle).await;
    within(session.handle.start(says("hello there")))
        .await
        .expect("admitted");
    let (seen, _) = until_ended(&mut events).await;
    let after_prompt: Vec<Arc<Event>> = seen
        .iter()
        .skip_while(|event| !matches!(&***event, Event::Recorded(_)))
        .cloned()
        .collect();
    let titled = records(&after_prompt);
    assert_eq!(titled.len(), 1, "{seen:?}");
    assert_eq!(
        titled[0].row.as_ref().map(|row| row.title.as_str()),
        Some("hello there")
    );
    within(session.handle.start(says("and again")))
        .await
        .expect("admitted");
    let (seen, _) = until_ended(&mut events).await;
    assert!(records(&seen).is_empty(), "{seen:?}");
}

/// A level the cell's own set does not admit is refused by that rule, the one every call is
/// judged by, and nothing moves.
#[tokio::test(start_paused = true)]
async fn a_disabled_level_is_refused_by_the_cells_own_set() {
    let session = Setup::new(Vec::new())
        .enabling(
            EnabledPermissions::from_levels([Permission::None, Permission::Read]).expect("a set"),
        )
        .open()
        .await;
    let refused = within(
        session
            .handle
            .set(SettingChange::Level(Permission::Unrestricted)),
    )
    .await;
    assert!(
        matches!(&refused, Err(MekaError::DisabledLevel { level, .. }) if level == "unrestricted"),
        "{refused:?}"
    );
    assert_eq!(session.agent.cells().permission.get(), Permission::Read);
}

/// A profile the installation does not configure and a project the store does not have are
/// refused by their own rules, and nothing moves.
#[tokio::test(start_paused = true)]
async fn an_unknown_profile_and_an_unknown_project_are_refused() {
    let session = Setup::new(Vec::new()).open().await;
    let profile = within(
        session
            .handle
            .set(SettingChange::Profile("missing".to_string())),
    )
    .await;
    assert!(
        matches!(&profile, Err(MekaError::ProfileNotConfigured { name, .. }) if name == "missing"),
        "{profile:?}"
    );
    let project = within(
        session
            .handle
            .set(SettingChange::Project(Some("missing".to_string()))),
    )
    .await;
    assert!(
        matches!(&project, Err(MekaError::UnknownProject { name, .. }) if name == "missing"),
        "{project:?}"
    );
    assert_eq!(session.agent.profile(), "test-profile");
    assert_eq!(session.agent.project(), None);
}

/// The tools a session's turns may call, as its registry lists them.
#[tokio::test(start_paused = true)]
async fn the_tools_are_what_the_turns_may_call() {
    let session = Setup::new(Vec::new())
        .tools(vec![Arc::new(Echo)])
        .open()
        .await;
    let tools = within(session.handle.tools()).await.expect("the tools");
    let echo = tools
        .iter()
        .find(|tool| tool.name == "echo")
        .expect("the echo tool");
    assert_eq!(
        (echo.description.as_str(), echo.permission, echo.deferred),
        ("Say it back.", Permission::Read, false)
    );
}

// Absence.

/// Start `turn` on a session nobody is attached to and see it reach the tool it waits in, with the
/// clock where the turn started: nothing was waited out yet.
async fn started_with_nobody_attached(session: &Opened, reached: &Notify, turn: NewTurn) {
    let start = tokio::time::Instant::now();
    within(session.handle.start(turn)).await.expect("admitted");
    within(reached.notified()).await;
    assert_eq!(
        tokio::time::Instant::now(),
        start,
        "the clock has stood still"
    );
}

/// A session whose turn waits in a tool until it is stopped, and the tool's two signals.
async fn waiting_in_a_tool() -> (Opened, Arc<Notify>, Arc<Notify>) {
    let reached = Arc::new(Notify::new());
    let stopped = Arc::new(Notify::new());
    let session = Setup::new(vec![
        tool_round(vec![call("call-1", "wait", serde_json::json!({}))]),
        text_round("never"),
    ])
    .tools(vec![Arc::new(WaitsToBeStopped {
        reached: Arc::clone(&reached),
        stopped: Arc::clone(&stopped),
    })])
    .open()
    .await;
    (session, reached, stopped)
}

/// How the turn of a session an observer attaches to now ended: from the snapshot when it has,
/// else from the events that follow it.
async fn how_it_ended(session: &Opened) -> TurnClosing {
    let (mut events, snapshot) = attach(&session.handle, Observer::default()).await;
    match snapshot.last_turn {
        Some(closing) if snapshot.turn.is_none() => closing.event,
        _ => until_ended(&mut events).await.1,
    }
}

/// A held turn nobody has been attached to for the grace is stopped as abandoned.
#[tokio::test(start_paused = true)]
async fn a_held_turn_with_nobody_attached_past_the_grace_is_stopped_as_abandoned() {
    let (session, reached, stopped) = waiting_in_a_tool().await;
    started_with_nobody_attached(&session, &reached, holding_on("wait")).await;
    tokio::time::advance(GRACE + Duration::from_millis(1)).await;
    within(stopped.notified()).await;
    let ended = how_it_ended(&session).await;
    assert_eq!(
        (ended.ending.status, ended.ending.reason),
        (TurnStatus::Canceled, Some(CancelReason::Abandoned))
    );
}

/// A held turn nobody has been attached to for just short of the grace runs on; an observer that
/// attaches then clears the grace.
#[tokio::test(start_paused = true)]
async fn a_held_turn_with_nobody_attached_just_short_of_the_grace_runs_on() {
    let (session, reached, stopped) = waiting_in_a_tool().await;
    started_with_nobody_attached(&session, &reached, holding_on("wait")).await;
    // The clock runs on by itself while nothing else can, up to just short of the grace.
    let short = GRACE - Duration::from_millis(1);
    assert!(
        tokio::time::timeout(short, stopped.notified())
            .await
            .is_err(),
        "nothing stopped it"
    );
    let (mut events, _) = attach(&session.handle, Observer::default()).await;
    assert!(
        matches!(session.handle.live().state, SessionState::Busy(_)),
        "{:?}",
        session.handle.live().state
    );
    tokio::time::advance(GRACE * 2).await;
    within(session.handle.stop(None)).await.expect("stopped");
    let (_, ended) = until_ended(&mut events).await;
    assert_eq!(ended.ending.reason, Some(CancelReason::Client));
}

/// An observer that attaches in time clears the grace, and the absence that follows its leaving
/// starts a grace of its own, from then.
#[tokio::test(start_paused = true)]
async fn an_observer_attaching_in_time_clears_the_grace_and_a_later_absence_starts_a_new_one() {
    let (session, reached, stopped) = waiting_in_a_tool().await;
    started_with_nobody_attached(&session, &reached, holding_on("wait")).await;
    tokio::time::advance(GRACE - Duration::from_millis(1)).await;
    let left = tokio::time::Instant::now();
    drop(watch(&session.handle).await);
    // Waited out by the clock alone: the stop comes when the grace that began as the observer
    // left runs out, not when the first would have.
    within(stopped.notified()).await;
    assert_eq!(tokio::time::Instant::now() - left, GRACE);
    let ended = how_it_ended(&session).await;
    assert_eq!(ended.ending.reason, Some(CancelReason::Abandoned));
}

/// A turn that is not held runs on with nobody attached, however long.
#[tokio::test(start_paused = true)]
async fn a_turn_that_is_not_held_runs_on_with_nobody_attached() {
    let (session, reached, stopped) = waiting_in_a_tool().await;
    started_with_nobody_attached(&session, &reached, says("wait")).await;
    assert!(
        tokio::time::timeout(GRACE * 10, stopped.notified())
            .await
            .is_err(),
        "nothing stopped it"
    );
    let (mut events, _) = attach(&session.handle, Observer::default()).await;
    assert!(
        matches!(session.handle.live().state, SessionState::Busy(_)),
        "{:?}",
        session.handle.live().state
    );
    within(session.handle.stop(None)).await.expect("stopped");
    let (_, ended) = until_ended(&mut events).await;
    assert_eq!(ended.ending.reason, Some(CancelReason::Client));
}

// Lag.

/// A round that streams `words` words, one part delta each, then holds until `gate` when there is
/// one, and ends.
fn streaming(words: std::ops::Range<usize>, gate: Option<&CancellationToken>) -> Vec<MockEvent> {
    let mut round: Vec<MockEvent> = words
        .map(|n| MockEvent::Text {
            text: format!("{n} "),
        })
        .collect();
    if let Some(gate) = gate {
        round.push(MockEvent::Hold { gate: gate.clone() });
    }
    round.push(MockEvent::MessageEnd {
        stop_reason: MockStopReason::EndTurn,
    });
    round
}

/// More events than an observer's buffer holds, streamed in one round.
const FLOOD: usize = 300;

/// The only observer of a held turn falling behind has the turn stopped at once, as lagging.
#[tokio::test(start_paused = true)]
async fn the_only_observer_of_a_held_turn_falling_behind_stops_it_at_once() {
    let never = CancellationToken::new();
    let closing = Trap::at(Spot::RowsClose, Act::Hold);
    let session = Setup::new(vec![streaming(0..FLOOD, Some(&never))])
        .trapped(Arc::clone(&closing))
        .open()
        .await;
    let (mut slow, _) = attach(&session.handle, Observer::default()).await;
    let start = tokio::time::Instant::now();
    within(session.handle.start(holding_on("flood")))
        .await
        .expect("admitted");
    // The turn reaches its end without anyone reading: only a stop lets the round go on.
    within(closing.reached.notified()).await;
    closing.open.notify_one();
    let (seen, ended) = until_ended(&mut slow).await;
    assert!(
        seen.iter()
            .any(|event| matches!(**event, Event::Gap { .. })),
        "it fell behind"
    );
    assert_eq!(
        (ended.ending.status, ended.ending.reason),
        (TurnStatus::Canceled, Some(CancelReason::SseLag))
    );
    assert_eq!(
        tokio::time::Instant::now(),
        start,
        "stopped at once, on no timer"
    );
}

/// One of two observers of a held turn falling behind stops nothing: it goes on from its gap.
#[tokio::test(start_paused = true)]
async fn one_of_two_observers_falling_behind_stops_nothing() {
    let between = CancellationToken::new();
    let mut round = streaming(0..200, Some(&between));
    round.pop();
    round.extend(streaming(200..FLOOD, None));
    let session = Setup::new(vec![round]).open().await;
    let (mut slow, _) = attach(&session.handle, Observer::default()).await;
    let (mut reading, _) = attach(&session.handle, Observer::default()).await;
    within(session.handle.start(holding_on("flood")))
        .await
        .expect("admitted");
    seen_until(&mut reading, |event| says_words(event, "199 ")).await;
    between.cancel();
    let (_, ended) = until_ended(&mut reading).await;
    assert_eq!(ended.ending.status, TurnStatus::Succeeded);
    let (seen, _) = until_ended(&mut slow).await;
    assert!(
        seen.iter()
            .any(|event| matches!(**event, Event::Gap { .. })),
        "the other fell behind"
    );
}

/// Beside a lone reader of a held turn, a reader whose attachment holds no turn is not counted: the
/// lone one falling behind stops the turn at once, both reading nothing.
#[tokio::test(start_paused = true)]
async fn a_reader_holding_no_turn_is_not_counted_beside_a_lone_reader_that_falls_behind() {
    let never = CancellationToken::new();
    let closing = Trap::at(Spot::RowsClose, Act::Hold);
    let session = Setup::new(vec![streaming(0..FLOOD, Some(&never))])
        .trapped(Arc::clone(&closing))
        .open()
        .await;
    let (mut slow, _) = attach(&session.handle, Observer::default()).await;
    let (_beside, _) = attach(&session.handle, Observer {
        holds_no_turn: true,
        ..Observer::default()
    })
    .await;
    within(session.handle.start(holding_on("flood")))
        .await
        .expect("admitted");
    // The turn reaches its end without anyone reading: only a stop lets the round go on.
    within(closing.reached.notified()).await;
    closing.open.notify_one();
    let (_, ended) = until_ended(&mut slow).await;
    assert_eq!(
        (ended.ending.status, ended.ending.reason),
        (TurnStatus::Canceled, Some(CancelReason::SseLag))
    );
}

/// A reader whose attachment holds no turn is never the lone reader whose falling behind stops a
/// held turn: alone, it goes on from its gap and the turn ends as it would have.
#[tokio::test(start_paused = true)]
async fn a_reader_holding_no_turn_falling_behind_alone_stops_nothing() {
    let closing = Trap::at(Spot::RowsClose, Act::Hold);
    let session = Setup::new(vec![streaming(0..FLOOD, None)])
        .holding(1)
        .trapped(Arc::clone(&closing))
        .open()
        .await;
    let (mut reading_on, _) = attach(&session.handle, Observer {
        holds_no_turn: true,
        ..Observer::default()
    })
    .await;
    let start = tokio::time::Instant::now();
    within(session.handle.start(holding_on("flood")))
        .await
        .expect("admitted");
    // Read only once the flood has been published past its buffer.
    within(closing.reached.notified()).await;
    closing.open.notify_one();
    let (seen, ended) = until_ended(&mut reading_on).await;
    assert!(
        seen.iter()
            .any(|event| matches!(**event, Event::Gap { .. })),
        "it fell behind"
    );
    assert_eq!(ended.ending.status, TurnStatus::Succeeded);
    assert_eq!(tokio::time::Instant::now(), start, "on no timer");
}

/// A reader whose attachment holds no turn keeps no held turn from being stopped as abandoned:
/// attached alone as the turn is announced, the grace runs from then, and another attaching
/// within it starts no grace again.
#[tokio::test(start_paused = true)]
async fn a_reader_holding_no_turn_keeps_no_held_turn_from_being_abandoned() {
    let (session, reached, stopped) = waiting_in_a_tool().await;
    let reading_on = Observer {
        holds_no_turn: true,
        ..Observer::default()
    };
    let (_first, _) = attach(&session.handle, reading_on.clone()).await;
    let start = tokio::time::Instant::now();
    started_with_nobody_attached(&session, &reached, holding_on("wait")).await;
    tokio::time::advance(GRACE - Duration::from_millis(1)).await;
    let (_second, _) = attach(&session.handle, reading_on).await;
    within(stopped.notified()).await;
    assert_eq!(tokio::time::Instant::now() - start, GRACE);
    let ended = how_it_ended(&session).await;
    assert_eq!(
        (ended.ending.status, ended.ending.reason),
        (TurnStatus::Canceled, Some(CancelReason::Abandoned))
    );
}

/// A turn that is not held is not stopped when its only observer falls behind.
#[tokio::test(start_paused = true)]
async fn a_turn_that_is_not_held_is_not_stopped_when_its_observer_falls_behind() {
    let reached = Arc::new(Notify::new());
    let open = Arc::new(Notify::new());
    let mut flood = streaming(0..FLOOD, None);
    flood.pop();
    flood.extend(tool_round(vec![call(
        "call-1",
        "gate",
        serde_json::json!({}),
    )]));
    // A channel of one report keeps the engine a report ahead of the session at most, so the
    // flood has been published by the time the call after it runs.
    let session = Setup::new(vec![flood, text_round("done")])
        .holding(1)
        .tools(vec![Arc::new(Gate {
            reached: Arc::clone(&reached),
            open: Arc::clone(&open),
        })])
        .open()
        .await;
    let (mut slow, _) = attach(&session.handle, Observer::default()).await;
    within(session.handle.start(says("flood")))
        .await
        .expect("admitted");
    within(reached.notified()).await;
    open.notify_one();
    let (seen, ended) = until_ended(&mut slow).await;
    assert!(
        seen.iter()
            .any(|event| matches!(**event, Event::Gap { .. })),
        "it fell behind"
    );
    assert_eq!(ended.ending.status, TurnStatus::Succeeded);
}

// More of the settings and the absence rules.

/// The deadline of a held turn that ended within its grace does not stop the next turn: a turn
/// that is not held runs on past the moment the first would have been abandoned.
#[tokio::test(start_paused = true)]
async fn the_deadline_a_held_turn_left_does_not_stop_the_next_turn() {
    let reached = Arc::new(Notify::new());
    let stopped = Arc::new(Notify::new());
    let given_back = Arc::new(Notify::new());
    let session = Setup::new(vec![
        text_round("quick"),
        tool_round(vec![call("call-1", "wait", serde_json::json!({}))]),
        text_round("never"),
    ])
    .tools(vec![Arc::new(WaitsToBeStopped {
        reached: Arc::clone(&reached),
        stopped: Arc::clone(&stopped),
    })])
    .slots(Arc::new(GivenBack(Arc::clone(&given_back))))
    .open()
    .await;
    let start = tokio::time::Instant::now();
    within(session.handle.start(holding_on("quick")))
        .await
        .expect("admitted");
    within(given_back.notified()).await;
    assert_eq!(
        tokio::time::Instant::now(),
        start,
        "the held turn ended within its grace"
    );
    started_with_nobody_attached(&session, &reached, says("wait")).await;
    assert!(
        tokio::time::timeout(GRACE * 2, stopped.notified())
            .await
            .is_err(),
        "nothing stopped it"
    );
}

/// A fire handed to a session that is closing is answered that it is closed, and neither told nor
/// opened on there: whoever handed it tells it, as a fire handed to nobody.
#[tokio::test(start_paused = true)]
async fn a_fire_handed_to_a_closing_session_is_answered_closed_and_told_nothing() {
    let gate = CancellationToken::new();
    let closing = Trap::at(Spot::RowsClose, Act::Hold);
    let session = Setup::new(vec![held(&gate)])
        .trapped(Arc::clone(&closing))
        .open()
        .await;
    let row = session.row.expect("the row");
    let mut events = watch(&session.handle).await;
    within(session.handle.start(says("one")))
        .await
        .expect("admitted");
    requests_reach(&session.provider, 1).await;
    let released = session.handle.release(Undelivered::Stay);
    // The stopped turn is held at its end, so the session is closing and still serving.
    within(closing.reached.notified()).await;
    let fire = fire_next(&session.store, row).await;
    let told = within(session.handle.arrived(fire.item_id)).await;
    assert!(matches!(told, Err(MekaError::SessionClosed)), "{told:?}");
    closing.open.notify_one();
    within(released).await.expect("released");
    let seen = until_closed(&mut events).await;
    assert!(
        !inbox_changes(&seen)
            .iter()
            .any(|(item, ..)| *item == fire.item_id),
        "{seen:?}"
    );
}

/// A setting and the tools asked of a session that is closing are answered that it is closed.
#[tokio::test(start_paused = true)]
async fn a_set_and_the_tools_asked_while_the_session_closes_are_answered_that_it_is_closed() {
    let gate = CancellationToken::new();
    let closing = Trap::at(Spot::RowsClose, Act::Hold);
    let session = Setup::new(vec![held(&gate)])
        .trapped(Arc::clone(&closing))
        .open()
        .await;
    within(session.handle.start(says("one")))
        .await
        .expect("admitted");
    requests_reach(&session.provider, 1).await;
    let released = session.handle.release(Undelivered::Stay);
    // The stopped turn is held at its end, so the session is closing and still serving.
    within(closing.reached.notified()).await;
    let set = within(
        session
            .handle
            .set(SettingChange::Level(Permission::Workspace)),
    )
    .await;
    assert!(matches!(set, Err(MekaError::SessionClosed)), "{set:?}");
    let tools = within(session.handle.tools()).await;
    assert!(matches!(tools, Err(MekaError::SessionClosed)), "{tools:?}");
    let enqueued = within(session.handle.enqueue(followup("late"))).await;
    assert!(
        matches!(enqueued, Err(MekaError::SessionClosed)),
        "{enqueued:?}"
    );
    let withdrawn = within(session.handle.withdraw(Uuid::new_v4())).await;
    assert!(
        matches!(withdrawn, Err(MekaError::SessionClosed)),
        "{withdrawn:?}"
    );
    let canceled = within(session.handle.cancel_schedule(Uuid::new_v4().to_string())).await;
    assert!(
        matches!(canceled, Err(MekaError::SessionClosed)),
        "{canceled:?}"
    );
    closing.open.notify_one();
    within(released).await.expect("released");
}

/// A row read between the store taking the first prompt and the session publishing that row does
/// not take the title's record from those attached: what is owed follows what they were told, not
/// what a read found. Driven through the session's own steps in that order, which the handle
/// cannot pace: the loop's `select` is free to serve a read ahead of the row's report.
#[tokio::test(start_paused = true)]
async fn a_row_read_ahead_of_the_first_prompts_row_does_not_swallow_its_title() {
    let (parts, store, _provider, row, _mcp, _reports) = Setup::new(Vec::new()).parts().await;
    let row = row.expect("the row");
    let (mailbox, received) = mpsc::unbounded_channel::<Command>();
    let (shown, _live) = watch::channel(Live::OPENING);
    let mut session = Session::new(
        parts,
        Mailbox::new(received, mailbox.downgrade()),
        Arc::new(OnceLock::new()),
        shown,
    );
    session.read_the_row_at_open().await;
    let mut reader = session.publisher.attach(ReadFrom::Now);
    // The store takes the turn's opening message.
    store
        .save_events_atomic_marking_inbox(
            row,
            vec![LogEvent::Append(Message::user("hello there"))],
            &[],
            None,
        )
        .await
        .expect("the prompt");
    // A read is served first, and finds the title.
    let status = session.status().await.expect("status");
    assert_eq!(
        status.record.row.map(|row| row.title).as_deref(),
        Some("hello there")
    );
    // Then the row is published, the opening message of the turn in flight.
    let turn = Uuid::new_v4();
    let recorded = crate::history::history(
        &store,
        row,
        crate::history::HistoryEdge::After(RowPosition(0)),
        10,
    )
    .await
    .expect("history reads")
    .entries
    .pop()
    .expect("the prompt's row");
    session.in_flight = Some(InFlight::new(TurnOpening {
        turn_id: turn,
        source: TurnSource::Client,
        started_at: store.clock().now(),
        permission: Permission::Read,
        opened_on: OpenedOn::Nothing,
    }));
    session.publish(Event::Recorded(Recorded {
        turn_id: Some(turn),
        ..recorded
    }));
    session.title_if_owed().await;
    let told: Vec<String> = std::iter::from_fn(|| reader.next().now_or_never().flatten())
        .filter_map(|published| match &*published.event {
            Event::Session(record) => record.row.as_ref().map(|row| row.title.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(told, ["hello there"]);
}

/// A session opened on a compacted conversation, which holds no words of a person's while its row
/// has a title, tells no title at its next turn's opening: what was told starts from the row.
#[tokio::test(start_paused = true)]
async fn a_session_opened_on_a_compacted_conversation_tells_no_title_at_its_next_turn() {
    let session = Setup::new(vec![text_round("again")])
        .seeded(vec![
            Message::user("earlier words"),
            Message::assistant_text("Earlier."),
        ])
        .compacted()
        .open()
        .await;
    let conversation = session
        .store
        .load_conversation(session.row.expect("the row"))
        .await
        .expect("the conversation")
        .conversation;
    assert!(
        conversation
            .title_within(meka_base::conversation::TITLE_CHARS)
            .is_empty(),
        "the conversation holds no words of a person's"
    );
    assert_eq!(stored_row(&session).await.title, "earlier words");
    let mut events = watch(&session.handle).await;
    within(session.handle.start(says("and now")))
        .await
        .expect("admitted");
    let (seen, _) = until_ended(&mut events).await;
    assert!(records(&seen).is_empty(), "{seen:?}");
}

/// A title held before the row whose write the store refuses is let go: the record published with
/// the row has none, and the same title set again is a change, written.
#[tokio::test(start_paused = true)]
async fn a_held_title_the_store_refuses_is_let_go_and_written_when_set_again() {
    let session = Setup::new(vec![text_round("hello")])
        .unwritten()
        .open()
        .await;
    let mut events = watch(&session.handle).await;
    within(
        session
            .handle
            .set(SettingChange::Title(Some("named".to_string()))),
    )
    .await
    .expect("held");
    session
        .store
        .run_sql_for_test(
            "CREATE TRIGGER refuse_titles BEFORE UPDATE OF title, pinned_at ON sessions \
             BEGIN SELECT RAISE(ABORT, 'refused by the test'); END",
        )
        .await;
    within(session.handle.start(says("hi")))
        .await
        .expect("admitted");
    let (seen, _) = until_ended(&mut events).await;
    let announced = records(&seen)
        .into_iter()
        .find(|record| record.row.is_some())
        .expect("the row is announced");
    assert_eq!(announced.settings.title, None, "{announced:?}");
    session
        .store
        .run_sql_for_test("DROP TRIGGER refuse_titles")
        .await;
    let record = within(
        session
            .handle
            .set(SettingChange::Title(Some("named".to_string()))),
    )
    .await
    .expect("written");
    assert_eq!(record.row.map(|row| row.title).as_deref(), Some("named"));
}

/// A turn whose task dies as the engine says the session started, after the journal reported the
/// session's row and the engine set its own cell, leaves the session knowing its row: the first
/// record with a row was published, and a change after it writes the row.
#[tokio::test(start_paused = true)]
async fn a_turn_dying_as_it_says_the_session_started_leaves_the_session_knowing_its_row() {
    let session = Setup::new(vec![text_round("after")])
        .unwritten()
        .dying_at_session_started()
        .open()
        .await;
    let mut events = watch(&session.handle).await;
    let refused = within(session.handle.start(says("one"))).await;
    assert!(
        matches!(&refused, Err(MekaError::Internal(failure)) if failure == TASK_DIED),
        "{refused:?}"
    );
    let id = session.handle.id().expect("the session knows its id");
    let announced = records(&waiting(&mut events));
    assert!(
        announced.iter().any(|record| record.id() == Some(id)),
        "{announced:?}"
    );
    let record = within(
        session
            .handle
            .set(SettingChange::Title(Some("named".to_string()))),
    )
    .await
    .expect("set");
    assert_eq!(record.row.map(|row| row.title).as_deref(), Some("named"));
    let stored = session
        .store
        .session_info(id)
        .await
        .expect("the row reads")
        .expect("the row");
    assert_eq!(stored.title, "named");
}

/// A directory is held as `accept_cwd` answers it and one it refuses is refused; a title is held
/// as `normalize_title` answers it and one it refuses is refused.
#[tokio::test(start_paused = true)]
async fn a_directory_and_a_title_are_held_as_their_acceptors_answer_them() {
    let session = Setup::new(Vec::new()).open().await;
    let directory = tempfile::tempdir().expect("a directory");
    let file = directory.path().join("a file");
    std::fs::write(&file, "").expect("a file");
    let refused = within(session.handle.set(SettingChange::Directory(file))).await;
    assert!(matches!(refused, Err(MekaError::Usage(_))), "{refused:?}");
    std::fs::create_dir(directory.path().join("inner")).expect("a directory within");
    let record = within(session.handle.set(SettingChange::Directory(
        directory.path().join("inner").join(".."),
    )))
    .await
    .expect("the directory");
    assert_eq!(
        record.settings.directory,
        meka_base::workspace::canonical_for_test(directory.path())
    );
    let record = within(session.handle.set(SettingChange::Title(Some(
        "  a \u{7}named\n title ".to_string(),
    ))))
    .await
    .expect("the title");
    assert_eq!(record.settings.title.as_deref(), Some("a named title"));
    let refused = within(session.handle.set(SettingChange::Title(Some(
        "x".repeat(meka_base::conversation::TITLE_CHARS + 1),
    ))))
    .await;
    assert!(matches!(refused, Err(MekaError::Usage(_))), "{refused:?}");
}

// What waits for the session.

/// An item left for `row`'s session through another door, as a peer sends one.
async fn left_for(store: &Store, row: Uuid, class: meka_base::conversation::InboxClass) -> Uuid {
    store
        .inbox_store()
        .enqueue(
            meka_store::inbox::NewInboxItem::from_parts(
                row,
                class,
                Some("peer".to_string()),
                "a word from a peer",
            )
            .expect("an item"),
        )
        .await
        .expect("enqueued")
        .id
}

async fn item(store: &Store, id: Uuid) -> InboxItem {
    store
        .inbox_store()
        .get(id)
        .await
        .expect("the item reads")
        .expect("the item")
}

/// A message to leave for the session through its handle.
fn followup(body: &str) -> NewInboxItem {
    NewInboxItem {
        class: meka_base::conversation::InboxClass::Followup,
        source: Some("peer".to_string()),
        body: body.to_string(),
        key: None,
    }
}

/// The inbox changes among `seen`, each with the state it left.
fn inbox_changes(seen: &[Arc<Event>]) -> Vec<(Uuid, Option<InboxState>, InboxState)> {
    seen.iter()
        .filter_map(|event| match &**event {
            Event::Inbox(change) => Some((change.item.id, change.was, change.item.state())),
            _ => None,
        })
        .collect()
}

/// A finished background task of `row`'s session whose outcome no turn has read.
async fn finished_outcome(store: &Store, row: Uuid) -> String {
    ended_outcome(store, row, meka_base::task::TaskStatus::Completed).await
}

/// A background task of `row`'s session that ended as `status`, whose outcome no turn has read.
async fn ended_outcome(store: &Store, row: Uuid, status: meka_base::task::TaskStatus) -> String {
    let task = meka_base::task::BackgroundTask {
        id: Uuid::new_v4().to_string(),
        session_id: row,
        tool: "shell_execute".to_string(),
        label: "a long build".to_string(),
        status: meka_base::task::TaskStatus::Running,
        outcome: None,
        scratchpad_entry: None,
        started_at: start_of_the_tests(),
        finished_at: None,
        announced_at: None,
        delivered_at: None,
        subagent_id: None,
    };
    let background = store.background_store();
    background
        .start_background_task(&task)
        .await
        .expect("started");
    background
        .finish_background_task(&task.id, status, Some("it built".to_string()), None)
        .await
        .expect("finished");
    task.id
}

async fn delivered(store: &Store, task: &str) -> bool {
    store
        .background_store()
        .background_task_by_id(task)
        .await
        .expect("the task reads")
        .expect("the task")
        .delivered_at
        .is_some()
}

/// A wake opens a turn on an item another door left, which the turn delivers.
#[tokio::test(start_paused = true)]
async fn a_wake_opens_a_turn_on_an_item_that_waits() {
    let session = Setup::new(vec![text_round("read it")]).open().await;
    let row = session.row.expect("the row");
    let id = left_for(
        &session.store,
        row,
        meka_base::conversation::InboxClass::Followup,
    )
    .await;
    let mut events = watch(&session.handle).await;
    session.handle.wake();
    let (seen, ended) = until_ended(&mut events).await;
    let Some(Event::Turn(TurnEvent::Started(opening))) = seen.first().map(|event| &**event) else {
        panic!("a turn started: {seen:?}");
    };
    assert_eq!(
        (opening.source, &opening.opened_on),
        (TurnSource::Inbox, &OpenedOn::Inbox { items: vec![id] })
    );
    assert_eq!(ended.ending.status, TurnStatus::Succeeded);
    assert_eq!(
        item(&session.store, id).await.state(),
        InboxState::Delivered
    );
    assert!(
        inbox_changes(&seen)
            .iter()
            .any(|(changed, _, state)| *changed == id && *state == InboxState::Delivered),
        "its delivery is published: {seen:?}"
    );
}

/// An item left through the handle while the session is idle is published and opens a turn.
#[tokio::test(start_paused = true)]
async fn an_item_left_while_the_session_is_idle_opens_a_turn() {
    let session = Setup::new(vec![text_round("read it")]).open().await;
    let mut events = watch(&session.handle).await;
    let enqueued = within(session.handle.enqueue(followup("hello")))
        .await
        .expect("enqueued");
    assert!(!enqueued.replayed);
    let (seen, ended) = until_ended(&mut events).await;
    assert_eq!(
        inbox_changes(&seen).first(),
        Some(&(enqueued.item.id, None, InboxState::Pending)),
        "the item is published as it arrives: {seen:?}"
    );
    assert!(seen.iter().any(|event| is_started(event)));
    assert_eq!(ended.ending.status, TurnStatus::Succeeded);
    assert_eq!(
        item(&session.store, enqueued.item.id).await.state(),
        InboxState::Delivered
    );
}

/// An item left through the handle while a turn runs opens no turn of its own: the running turn
/// reads it at its next pause.
#[tokio::test(start_paused = true)]
async fn an_item_left_while_a_turn_runs_is_read_by_that_turn() {
    let reached = Arc::new(Notify::new());
    let open = Arc::new(Notify::new());
    let session = Setup::new(vec![
        tool_round(vec![call("call-1", "gate", serde_json::json!({}))]),
        text_round("read it"),
    ])
    .tools(vec![Arc::new(Gate {
        reached: Arc::clone(&reached),
        open: Arc::clone(&open),
    })])
    .open()
    .await;
    let mut events = watch(&session.handle).await;
    within(session.handle.start(says("go")))
        .await
        .expect("admitted");
    within(reached.notified()).await;
    let steer = NewInboxItem {
        class: meka_base::conversation::InboxClass::Steer,
        ..followup("and this")
    };
    let enqueued = within(session.handle.enqueue(steer))
        .await
        .expect("enqueued mid-turn");
    open.notify_one();
    let (seen, _) = until_ended(&mut events).await;
    assert_eq!(seen.iter().filter(|event| is_started(event)).count(), 1);
    assert_eq!(
        item(&session.store, enqueued.item.id).await.state(),
        InboxState::Delivered,
        "the running turn read it"
    );
    let status = within(session.handle.status()).await.expect("status");
    assert_eq!(status.state, SessionState::Idle);
}

/// A turn somebody stopped takes back what it was opened on, and what arrived since opens the next
/// turn at once, with no wake sent: the stop took everything the turn was opened on, so nothing
/// opens on it again.
#[tokio::test(start_paused = true)]
async fn a_stopped_turn_takes_back_what_it_opened_on_and_what_arrived_since_opens_at_once() {
    let gate = CancellationToken::new();
    let session = Setup::new(vec![holding(&gate), text_round("read it")])
        .open()
        .await;
    let row = session.row.expect("the row");
    let opened_on = left_for(
        &session.store,
        row,
        meka_base::conversation::InboxClass::Followup,
    )
    .await;
    let mut events = watch(&session.handle).await;
    session.handle.wake();
    requests_reach(&session.provider, 1).await;
    let arrived = left_for(
        &session.store,
        row,
        meka_base::conversation::InboxClass::Followup,
    )
    .await;
    within(session.handle.stop(None)).await.expect("stopped");
    let (_, ended) = until_ended(&mut events).await;
    assert_eq!(ended.ending.reason, Some(CancelReason::Client));
    let taken = item(&session.store, opened_on).await;
    assert_eq!(
        (taken.state(), taken.failure.as_deref()),
        (
            InboxState::Withdrawn,
            Some("the turn opened on it was canceled")
        )
    );
    let (_, ended) = until_ended(&mut events).await;
    assert_eq!(ended.ending.status, TurnStatus::Succeeded);
    assert_eq!(
        item(&session.store, arrived).await.state(),
        InboxState::Delivered
    );
    assert_eq!(session.provider.streams().len(), 2);
}

/// A turn on an item that was taken back while the turn started opens on nothing and changes
/// nothing, and what waits besides opens the next turn.
#[tokio::test(start_paused = true)]
async fn a_turn_that_opened_on_nothing_lets_what_waits_open_the_next() {
    let starting = Trap::at(Spot::TurnsRow, Act::Hold);
    let session = Setup::new(vec![text_round("read it")])
        .trapped(Arc::clone(&starting))
        .open()
        .await;
    let row = session.row.expect("the row");
    let first = left_for(
        &session.store,
        row,
        meka_base::conversation::InboxClass::Followup,
    )
    .await;
    let mut events = watch(&session.handle).await;
    session.handle.wake();
    within(starting.reached.notified()).await;
    let second = left_for(
        &session.store,
        row,
        meka_base::conversation::InboxClass::Followup,
    )
    .await;
    session
        .store
        .inbox_store()
        .withdraw(first, None, None)
        .await
        .expect("taken back");
    starting.open.notify_one();
    let (_, ended) = until_ended(&mut events).await;
    assert_eq!(
        ended.ending.status,
        TurnStatus::Canceled,
        "it opened on nothing"
    );
    let (_, ended) = until_ended(&mut events).await;
    assert_eq!(ended.ending.status, TurnStatus::Succeeded);
    assert_eq!(
        item(&session.store, second).await.state(),
        InboxState::Delivered
    );
}

/// The items a stopped turn was opened on and did not read are taken back, published.
#[tokio::test(start_paused = true)]
async fn the_items_a_stopped_turn_did_not_read_are_taken_back() {
    let gate = CancellationToken::new();
    let session = Setup::new(vec![holding(&gate)]).open().await;
    let row = session.row.expect("the row");
    let id = left_for(
        &session.store,
        row,
        meka_base::conversation::InboxClass::Followup,
    )
    .await;
    let mut events = watch(&session.handle).await;
    session.handle.wake();
    requests_reach(&session.provider, 1).await;
    within(session.handle.stop(None)).await.expect("stopped");
    let (seen, _) = until_ended(&mut events).await;
    let taken = item(&session.store, id).await;
    assert_eq!(
        (taken.state(), taken.failure.as_deref()),
        (
            InboxState::Withdrawn,
            Some("the turn opened on it was canceled")
        )
    );
    assert!(
        inbox_changes(&seen).contains(&(id, Some(InboxState::Pending), InboxState::Withdrawn)),
        "{seen:?}"
    );
}

/// The items a turn stopped for the process shutting down did not read are left waiting, for
/// whoever serves the session next.
#[tokio::test(start_paused = true)]
async fn the_items_a_turn_stopped_at_shutdown_did_not_read_wait_on() {
    let gate = CancellationToken::new();
    let session = Setup::new(vec![holding(&gate)]).open().await;
    let row = session.row.expect("the row");
    let id = left_for(
        &session.store,
        row,
        meka_base::conversation::InboxClass::Followup,
    )
    .await;
    let mut events = watch(&session.handle).await;
    session.handle.wake();
    requests_reach(&session.provider, 1).await;
    within(session.handle.stop_for(None, CancelReason::ServerShutdown))
        .await
        .expect("stopped");
    until_ended(&mut events).await;
    assert_eq!(item(&session.store, id).await.state(), InboxState::Pending);
}

/// A turn on an item that somebody stopped, given up on when it outlives the grace of a release
/// that follows, takes back what it was opened on as any stopped turn does: why it was stopped
/// decides, not how its task ended.
#[tokio::test(start_paused = true)]
async fn the_items_of_a_stopped_turn_given_up_on_are_taken_back() {
    let session = Setup::new(vec![vec![MockEvent::Stall { ms: 60_000 }]])
        .open()
        .await;
    let row = session.row.expect("the row");
    let id = left_for(
        &session.store,
        row,
        meka_base::conversation::InboxClass::Followup,
    )
    .await;
    let mut events = watch(&session.handle).await;
    session.handle.wake();
    requests_reach(&session.provider, 1).await;
    within(session.handle.stop(None)).await.expect("stopped");
    let released = within(
        session
            .handle
            .release_within(Duration::from_secs(5), Undelivered::Stay),
    )
    .await
    .expect("released");
    assert!(released.abandoned, "the turn outlived the grace");
    let (_, ended) = until_ended(&mut events).await;
    assert_eq!(
        (ended.ending.status, ended.ending.reason),
        (TurnStatus::Canceled, Some(CancelReason::Client))
    );
    let taken = item(&session.store, id).await;
    assert_eq!(
        (taken.state(), taken.failure.as_deref()),
        (
            InboxState::Withdrawn,
            Some("the turn opened on it was canceled")
        )
    );
}

/// The items a turn failed on, where waiting cannot help, are given up on at once with the
/// failure as the reason; nothing opens again on them.
#[tokio::test(start_paused = true)]
async fn the_items_of_a_turn_that_failed_for_good_are_given_up_at_once() {
    let session = Setup::new(vec![vec![MockEvent::Fail {
        message: "no".to_string(),
    }]])
    .open()
    .await;
    let row = session.row.expect("the row");
    let id = left_for(
        &session.store,
        row,
        meka_base::conversation::InboxClass::Followup,
    )
    .await;
    let mut events = watch(&session.handle).await;
    session.handle.wake();
    let (seen, ended) = until_ended(&mut events).await;
    assert_eq!(ended.ending.status, TurnStatus::Failed);
    let given_up = item(&session.store, id).await;
    assert_eq!(given_up.state(), InboxState::Withdrawn);
    assert!(
        given_up.failure.as_deref().is_some_and(|reason| reason
            .starts_with("the turn opened on it failed, and waiting would not change that")),
        "{given_up:?}"
    );
    assert!(inbox_changes(&seen).contains(&(id, Some(InboxState::Pending), InboxState::Withdrawn)));
    let status = within(session.handle.status()).await.expect("status");
    assert_eq!(
        status.state,
        SessionState::Idle,
        "nothing opens again on it"
    );
    assert_eq!(session.provider.streams().len(), 1);
}

/// A turn on items that the engine refuses at its admission is told to nobody, and its items wait
/// on, put off.
#[tokio::test(start_paused = true)]
async fn a_wake_turn_the_engine_refuses_is_told_to_nobody_and_its_item_waits() {
    let session = Setup::new(Vec::new()).gated_by_a_server_down().open().await;
    let row = session.row.expect("the row");
    let id = left_for(
        &session.store,
        row,
        meka_base::conversation::InboxClass::Followup,
    )
    .await;
    let mut events = watch(&session.handle).await;
    session.handle.wake();
    // Served once the refusal is settled: the mailbox is not read while the engine admits.
    let status = within(session.handle.status()).await.expect("status");
    assert_eq!(status.state, SessionState::Idle);
    let published = waiting(&mut events);
    assert!(
        !published.iter().any(|event| of_a_turn(event)),
        "{published:?}"
    );
    let waits = item(&session.store, id).await;
    assert_eq!((waits.state(), waits.attempts), (InboxState::Pending, 1));
    assert!(waits.not_before.is_some(), "put off");
    assert_eq!(inbox_changes(&published), [(
        id,
        Some(InboxState::Pending),
        InboxState::Pending
    )]);
}

/// The items a turn failed on, where waiting can help, are put off by a delay that grows with
/// each attempt, and given up on once the next would land past the ceiling.
#[tokio::test(start_paused = true)]
async fn the_items_of_a_turn_that_failed_for_now_are_put_off_until_the_ceiling() {
    let session = Setup::new(Vec::new()).gated_by_a_server_down().open().await;
    let row = session.row.expect("the row");
    let id = left_for(
        &session.store,
        row,
        meka_base::conversation::InboxClass::Followup,
    )
    .await;
    let enqueued_at = item(&session.store, id).await.created_at;
    let mut not_before = Vec::new();
    for _ in 0..2 {
        session.handle.wake();
        within(session.handle.status()).await.expect("status");
        let waits = item(&session.store, id).await;
        let at = waits.not_before.expect("put off");
        not_before.push((at - enqueued_at).num_seconds());
        tokio::time::advance((at - session.store.clock().now()).to_std().expect("ahead")).await;
    }
    assert_eq!(not_before, [10, 30], "ten seconds, then twenty more");
    session.handle.wake();
    within(session.handle.status()).await.expect("status");
    let given_up = item(&session.store, id).await;
    assert_eq!(given_up.state(), InboxState::Withdrawn);
    assert_eq!(
        given_up.failure.as_deref(),
        Some("no turn could deliver it in 3 attempt(s) within the retry ceiling of 1 minute"),
        "the third would land past the ceiling"
    );
}

/// Have the store refuse every write of `column` on an inbox item from here on, as a full disk
/// refuses it, while every read and every other write goes on.
async fn refuse_inbox_writes_of(store: &Store, column: &str) {
    store
        .run_sql_for_test(&format!(
            "CREATE TRIGGER refuse_{column} BEFORE UPDATE OF {column} ON inbox_items \
             BEGIN SELECT RAISE(ABORT, 'database or disk is full'); END;"
        ))
        .await;
}

async fn accept_inbox_writes_of(store: &Store, column: &str) {
    store
        .run_sql_for_test(&format!("DROP TRIGGER refuse_{column}"))
        .await;
}

/// A turn on an item that failed for now, whose put-off the store refuses, opens no turn on the
/// item again at once: the item waits, as it was, for a later wake.
#[tokio::test(start_paused = true)]
async fn an_item_whose_put_off_cannot_be_written_does_not_open_turn_after_turn() {
    let session = Setup::new(vec![
        vec![MockEvent::FailExhausted {
            message: "down".to_string(),
            resets_after_secs: None,
        }],
        text_round("read it"),
    ])
    .open()
    .await;
    let row = session.row.expect("the row");
    let id = left_for(
        &session.store,
        row,
        meka_base::conversation::InboxClass::Followup,
    )
    .await;
    refuse_inbox_writes_of(&session.store, "attempts").await;
    let mut events = watch(&session.handle).await;
    session.handle.wake();
    let (_, ended) = until_ended(&mut events).await;
    assert_eq!(ended.ending.status, TurnStatus::Failed);
    let status = within(session.handle.status()).await.expect("status");
    assert_eq!(
        status.state,
        SessionState::Idle,
        "no turn opened again on it"
    );
    assert_eq!(session.provider.streams().len(), 1, "one request was sent");
    let waits = item(&session.store, id).await;
    assert_eq!((waits.state(), waits.attempts), (InboxState::Pending, 0));
    accept_inbox_writes_of(&session.store, "attempts").await;
    session.handle.wake();
    let (_, ended) = until_ended(&mut events).await;
    assert_eq!(ended.ending.status, TurnStatus::Succeeded);
    assert_eq!(
        item(&session.store, id).await.state(),
        InboxState::Delivered
    );
}

/// A turn somebody stopped, whose item the store refuses to take back, opens no turn on the item
/// again at once: a turn on it would undo the stop.
#[tokio::test(start_paused = true)]
async fn an_item_a_stopped_turn_cannot_take_back_does_not_open_the_next_turn() {
    let gate = CancellationToken::new();
    let session = Setup::new(vec![holding(&gate), text_round("read it")])
        .open()
        .await;
    let row = session.row.expect("the row");
    let id = left_for(
        &session.store,
        row,
        meka_base::conversation::InboxClass::Followup,
    )
    .await;
    let mut events = watch(&session.handle).await;
    session.handle.wake();
    requests_reach(&session.provider, 1).await;
    refuse_inbox_writes_of(&session.store, "withdrawn_at").await;
    within(session.handle.stop(None)).await.expect("stopped");
    let (_, ended) = until_ended(&mut events).await;
    assert_eq!(ended.ending.reason, Some(CancelReason::Client));
    let status = within(session.handle.status()).await.expect("status");
    assert_eq!(
        status.state,
        SessionState::Idle,
        "no turn opened again on it"
    );
    assert_eq!(session.provider.streams().len(), 1, "one request was sent");
    assert_eq!(item(&session.store, id).await.state(), InboxState::Pending);
    accept_inbox_writes_of(&session.store, "withdrawn_at").await;
}

/// An item tried before that waited past the ceiling is given up on as the session wakes, and
/// opens no turn.
#[tokio::test(start_paused = true)]
async fn an_item_tried_and_waiting_past_the_ceiling_is_given_up_as_the_session_wakes() {
    let session = Setup::new(Vec::new()).gated_by_a_server_down().open().await;
    let row = session.row.expect("the row");
    let id = left_for(
        &session.store,
        row,
        meka_base::conversation::InboxClass::Followup,
    )
    .await;
    session.handle.wake();
    within(session.handle.status()).await.expect("status");
    assert_eq!(item(&session.store, id).await.attempts, 1);
    tokio::time::advance(CEILING + Duration::from_secs(1)).await;
    session.handle.wake();
    within(session.handle.status()).await.expect("status");
    let given_up = item(&session.store, id).await;
    assert_eq!(
        (given_up.state(), given_up.failure.as_deref()),
        (
            InboxState::Withdrawn,
            Some("no turn could deliver it in 1 attempt(s) within the retry ceiling of 1 minute")
        )
    );
}

/// Each inbox change `seen` told: the item, the state it is in, why it was withdrawn and whether a
/// failure came with it.
fn withdrawals(seen: &[Arc<Event>]) -> Vec<(Uuid, InboxState, Option<Withdrawal>, bool)> {
    seen.iter()
        .filter_map(|event| match &**event {
            Event::Inbox(change) => Some((
                change.item.id,
                change.item.state(),
                change.withdrawal,
                change.failure.is_some(),
            )),
            _ => None,
        })
        .collect()
}

/// Why an item was withdrawn is told on the change that withdrew it, and on no other: given up on
/// past the ceiling as the session wakes, with no failure to tell it from one that was asked for;
/// asked for, through the handle; the turn opened on it stopped. A put-off withdraws nothing.
#[tokio::test(start_paused = true)]
async fn an_item_withdrawn_is_told_why_and_no_other_change_says_a_withdrawal() {
    let session = Setup::new(Vec::new()).gated_by_a_server_down().open().await;
    let row = session.row.expect("the row");
    let followup = meka_base::conversation::InboxClass::Followup;
    let tried = left_for(&session.store, row, followup).await;
    let mut events = watch(&session.handle).await;
    session.handle.wake();
    within(session.handle.status()).await.expect("status");
    tokio::time::advance(CEILING + Duration::from_secs(1)).await;
    session.handle.wake();
    within(session.handle.status()).await.expect("status");
    let asked = left_for(&session.store, row, followup).await;
    within(session.handle.withdraw(asked))
        .await
        .expect("withdrawn");
    assert_eq!(withdrawals(&waiting(&mut events)), [
        (tried, InboxState::Pending, None, true),
        (
            tried,
            InboxState::Withdrawn,
            Some(Withdrawal::GivenUp),
            false
        ),
        (asked, InboxState::Withdrawn, Some(Withdrawal::Asked), false),
    ]);

    let gate = CancellationToken::new();
    let session = Setup::new(vec![holding(&gate)]).open().await;
    let row = session.row.expect("the row");
    let opened_on = left_for(&session.store, row, followup).await;
    let mut events = watch(&session.handle).await;
    session.handle.wake();
    requests_reach(&session.provider, 1).await;
    within(session.handle.stop(None)).await.expect("stopped");
    let (seen, _) = until_ended(&mut events).await;
    assert_eq!(
        withdrawals(&seen).last(),
        Some(&(
            opened_on,
            InboxState::Withdrawn,
            Some(Withdrawal::TurnStopped),
            false
        ))
    );
}

/// An item put off or given up on keeps its error as the process states it: put off for a refusal,
/// then given up on past the ceiling with what that attempt recorded, and given up on for a turn
/// that failed for good. A process that states none records none, as a put-off always does.
#[tokio::test(start_paused = true)]
async fn an_item_put_off_or_given_up_keeps_its_error_as_the_process_states_it() {
    let stating: ItemErrorText = Arc::new(|error: &MekaError| format!("stated: {error}"));
    let followup = meka_base::conversation::InboxClass::Followup;
    let session = Setup::new(Vec::new())
        .gated_by_a_server_down()
        .stating(Arc::clone(&stating))
        .open()
        .await;
    let row = session.row.expect("the row");
    let id = left_for(&session.store, row, followup).await;
    session.handle.wake();
    within(session.handle.status()).await.expect("status");
    let put_off = item(&session.store, id).await;
    assert_eq!(put_off.state(), InboxState::Pending);
    let stated = put_off.last_error.clone().expect("the refusal, stated");
    assert!(stated.starts_with("stated: "), "{stated}");
    tokio::time::advance(CEILING + Duration::from_secs(1)).await;
    session.handle.wake();
    within(session.handle.status()).await.expect("status");
    let given_up = item(&session.store, id).await;
    assert_eq!(
        (given_up.state(), given_up.last_error),
        (InboxState::Withdrawn, Some(stated))
    );

    let session = Setup::new(vec![vec![MockEvent::Fail {
        message: "no".to_string(),
    }]])
    .stating(stating)
    .open()
    .await;
    let row = session.row.expect("the row");
    let id = left_for(&session.store, row, followup).await;
    let mut events = watch(&session.handle).await;
    session.handle.wake();
    until_ended(&mut events).await;
    let given_up = item(&session.store, id).await;
    assert_eq!(given_up.state(), InboxState::Withdrawn);
    assert!(
        given_up
            .last_error
            .as_deref()
            .is_some_and(|error| error.starts_with("stated: ")),
        "{given_up:?}"
    );

    let session = Setup::new(Vec::new()).gated_by_a_server_down().open().await;
    let row = session.row.expect("the row");
    let id = left_for(&session.store, row, followup).await;
    session.handle.wake();
    within(session.handle.status()).await.expect("status");
    let put_off = item(&session.store, id).await;
    assert_eq!((put_off.attempts, put_off.last_error), (1, None));
}

/// The reason an item given up on for a turn that failed for good keeps, in its row and in the
/// change told, words the error as the process words it; a process that words none has the error's
/// own sentence there.
#[tokio::test(start_paused = true)]
async fn an_item_given_up_on_keeps_its_reason_as_the_process_words_the_error() {
    let followup = meka_base::conversation::InboxClass::Followup;
    let given_up_with = async |setup: Setup| {
        let session = setup.open().await;
        let row = session.row.expect("the row");
        let id = left_for(&session.store, row, followup).await;
        let mut events = watch(&session.handle).await;
        session.handle.wake();
        let (seen, ended) = until_ended(&mut events).await;
        let told = seen
            .iter()
            .rev()
            .find_map(|event| match &**event {
                Event::Inbox(change)
                    if change.item.id == id && change.item.state() == InboxState::Withdrawn =>
                {
                    Some(change.item.failure.clone())
                }
                _ => None,
            })
            .expect("told given up");
        let recorded = item(&session.store, id).await.failure;
        assert_eq!(told, recorded, "told as the row keeps it");
        (recorded.expect("a reason"), ended)
    };
    let failing = || {
        Setup::new(vec![vec![MockEvent::Fail {
            message: "no".to_string(),
        }]])
    };

    let (reason, _) = given_up_with(failing().wording(Arc::new(|error: &MekaError| {
        format!("worded: {}", error.to_string().len())
    })))
    .await;
    assert!(
        reason.starts_with(
            "the turn opened on it failed, and waiting would not change that: worded: "
        ),
        "{reason}"
    );
    let (reason, ended) = given_up_with(failing()).await;
    let error = ended.failure.expect("the turn's error");
    assert_eq!(
        reason,
        format!(
            "the turn opened on it failed, and waiting would not change that: {}",
            error.sentence()
        )
    );
}

/// The mailbox is not read while a turn a wake opened waits for the engine's admission, as it is
/// not for a start.
#[tokio::test(start_paused = true)]
async fn the_mailbox_is_not_read_while_a_wake_turn_waits_for_the_engine() {
    let starting = Trap::at(Spot::TurnsRow, Act::Hold);
    let session = Setup::new(vec![text_round("read it")])
        .trapped(Arc::clone(&starting))
        .open()
        .await;
    let row = session.row.expect("the row");
    left_for(
        &session.store,
        row,
        meka_base::conversation::InboxClass::Followup,
    )
    .await;
    let mut events = watch(&session.handle).await;
    session.handle.wake();
    within(starting.reached.notified()).await;
    // Answered by the session without an await of its own, so a read of the mailbox now would
    // answer it within these yields.
    let mut tools = session.handle.tools();
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    assert!(
        (&mut tools).now_or_never().is_none(),
        "not answered while the engine admits the turn"
    );
    starting.open.notify_one();
    within(tools).await.expect("the tools");
    let (_, ended) = until_ended(&mut events).await;
    assert_eq!(ended.ending.status, TurnStatus::Succeeded);
}

/// The opening of the turn whose start is the first event among `seen` but the outcomes told
/// as claimed for it.
fn started_after_its_claim(seen: &[Arc<Event>]) -> &TurnOpening {
    let at = seen
        .iter()
        .position(|event| is_started(event))
        .unwrap_or_else(|| panic!("a turn started: {seen:?}"));
    assert!(
        seen[..at]
            .iter()
            .all(|event| matches!(&**event, Event::Task(told) if told.delivered_at.is_some())),
        "only what it was claimed to carry is told ahead of its start: {seen:?}"
    );
    let Event::Turn(TurnEvent::Started(opening)) = &*seen[at] else {
        panic!("a turn started: {seen:?}");
    };
    opening
}

/// A wake opens a turn on the outcomes that are ready when no item waits.
#[tokio::test(start_paused = true)]
async fn a_wake_opens_a_turn_on_the_outcomes_ready_when_no_item_waits() {
    let session = Setup::new(vec![text_round("noted")])
        .with_background()
        .open()
        .await;
    let row = session.row.expect("the row");
    let task = finished_outcome(&session.store, row).await;
    let mut events = watch(&session.handle).await;
    session.handle.wake();
    let (seen, ended) = until_ended(&mut events).await;
    let opening = started_after_its_claim(&seen);
    assert_eq!(opening.source, TurnSource::Background);
    assert_eq!(ended.ending.status, TurnStatus::Succeeded);
    assert!(delivered(&session.store, &task).await);
}

/// A person's turn carries the outcomes that are ready in its opening message.
#[tokio::test(start_paused = true)]
async fn a_turn_carries_the_outcomes_ready_in_its_opening() {
    let session = Setup::new(vec![text_round("noted")])
        .with_background()
        .open()
        .await;
    let row = session.row.expect("the row");
    let task = finished_outcome(&session.store, row).await;
    within(session.handle.start(says("and?")))
        .await
        .expect("admitted");
    requests_reach(&session.provider, 1).await;
    let request = session.provider.streams().first().expect("asked").clone();
    assert!(
        request
            .messages
            .iter()
            .flat_map(|message| &message.content)
            .any(|block| matches!(block,
                ContentBlock::BackgroundReport { task_ids, .. } if task_ids.contains(&task))),
        "the report rides with the prompt"
    );
}

/// An outcome a turn claimed and did not read is put back, for the next turn.
#[tokio::test(start_paused = true)]
async fn an_outcome_a_turn_claimed_and_did_not_read_is_put_back() {
    let session = Setup::new(Vec::new())
        .with_background()
        .blind()
        .open()
        .await;
    let row = session.row.expect("the row");
    let task = finished_outcome(&session.store, row).await;
    let refused = within(session.handle.start(showing("look"))).await;
    assert!(refused.is_err(), "a profile that reads no images refuses");
    assert!(!delivered(&session.store, &task).await, "put back");
}

/// A release hands the outcomes not delivered yet back, marked delivered, when asked; and leaves
/// them for a later turn when not.
#[tokio::test(start_paused = true)]
async fn a_release_hands_the_outcomes_back_only_when_asked() {
    let session = Setup::new(Vec::new()).with_background().open().await;
    let row = session.row.expect("the row");
    let task = finished_outcome(&session.store, row).await;
    let released = within(session.handle.release(Undelivered::Stay))
        .await
        .expect("released");
    assert!(released.outcomes.is_empty());
    assert!(
        !delivered(&session.store, &task).await,
        "left for a later turn"
    );

    let session = Setup::new(Vec::new()).with_background().open().await;
    let row = session.row.expect("the row");
    let task = finished_outcome(&session.store, row).await;
    let released = within(session.handle.release(Undelivered::HandBack))
        .await
        .expect("released");
    assert_eq!(
        released
            .outcomes
            .iter()
            .map(|outcome| outcome.id.as_str())
            .collect::<Vec<_>>(),
        [task.as_str()]
    );
    assert!(delivered(&session.store, &task).await, "marked delivered");
}

/// A session whose first turn sends `tool`'s call to the background, its run reached once that turn
/// has ended.
async fn running_in_the_background(tool: Arc<dyn meka_tools::Tool>, reached: &Notify) -> Opened {
    let name = tool.definition().name;
    let session = Setup::new(vec![
        tool_round(vec![call(
            "c1",
            &name,
            serde_json::json!({"background": true}),
        )]),
        text_round("started"),
    ])
    .tools(vec![Arc::new(meka_tools::DetachableForTest(tool))])
    .with_background()
    .open()
    .await;
    let mut events = watch(&session.handle).await;
    within(session.handle.start(says("start it")))
        .await
        .expect("admitted");
    until_ended(&mut events).await;
    within(reached.notified()).await;
    session
}

/// A release that asks for the outcomes hands back what was ready when it was asked, and says it
/// told the one run to stop; the run it stopped is recorded interrupted and is not handed back,
/// so the session's next opening reports it. The outcome is made ready only once the session is
/// seen idle after its first turn: the wake at a turn's end runs after the end is published, and
/// one that finds the outcome ready opens a turn on it, whose opening delivers it ahead of the
/// release.
#[tokio::test(start_paused = true)]
async fn a_release_hands_back_what_was_ready_and_not_the_run_it_stops() {
    let reached = Arc::new(Notify::new());
    let waits = WaitsToBeStopped {
        reached: Arc::clone(&reached),
        stopped: Arc::new(Notify::new()),
    };
    let session = running_in_the_background(Arc::new(waits), &reached).await;
    let row = session.row.expect("the row");
    let running = session
        .store
        .background_store()
        .list_running_background_tasks(row)
        .await
        .expect("the tasks read");
    let [running] = running.as_slice() else {
        panic!("one run: {running:?}");
    };
    let status = within(session.handle.status()).await.expect("status");
    assert_eq!(status.state, SessionState::Idle);
    let ready = finished_outcome(&session.store, row).await;
    let released = within(session.handle.release(Undelivered::HandBack))
        .await
        .expect("released");
    assert_eq!(
        released
            .outcomes
            .iter()
            .map(|outcome| outcome.id.as_str())
            .collect::<Vec<_>>(),
        [ready.as_str()]
    );
    assert_eq!((released.runs_stopped, released.runs_given_up), (1, 0));
    let stopped = session
        .store
        .background_store()
        .background_task_by_id(&running.id)
        .await
        .expect("the task reads")
        .expect("the task");
    assert_eq!(
        (stopped.status, stopped.delivered_at),
        (TaskStatus::Interrupted, None)
    );
}

/// A run that does not end at a release's stop is given up on at its grace, which the release
/// says.
#[tokio::test(start_paused = true)]
async fn a_release_says_how_many_runs_it_gave_up_on() {
    let reached = Arc::new(Notify::new());
    let gate = Gate {
        reached: Arc::clone(&reached),
        open: Arc::new(Notify::new()),
    };
    let session = running_in_the_background(Arc::new(gate), &reached).await;
    let released = within(session.handle.release(Undelivered::Stay))
        .await
        .expect("released");
    assert_eq!((released.runs_stopped, released.runs_given_up), (1, 1));
}

/// A session whose run of `tool`, reached, went to the background in its first turn and whose
/// second turn holds: the run's task, and an outcome that was ready before the releases a test
/// sends.
async fn releasing_mid_turn(
    tool: Arc<dyn meka_tools::Tool>,
    reached: &Notify,
) -> (Opened, String, String) {
    let name = tool.definition().name;
    let session = Setup::new(vec![
        tool_round(vec![call(
            "c1",
            &name,
            serde_json::json!({"background": true}),
        )]),
        text_round("started"),
        held(&CancellationToken::new()),
    ])
    .tools(vec![Arc::new(meka_tools::DetachableForTest(tool))])
    .with_background()
    .open()
    .await;
    let row = session.row.expect("the row");
    let mut events = watch(&session.handle).await;
    within(session.handle.start(says("start it")))
        .await
        .expect("admitted");
    until_ended(&mut events).await;
    within(reached.notified()).await;
    let running = session
        .store
        .background_store()
        .list_running_background_tasks(row)
        .await
        .expect("the tasks read");
    let running = running.first().expect("one run").id.clone();
    within(session.handle.start(says("hold")))
        .await
        .expect("admitted");
    requests_reach(&session.provider, 3).await;
    let ready = finished_outcome(&session.store, row).await;
    (session, running, ready)
}

/// The outcomes a release hands back, by id.
fn handed_back(released: &Released) -> Vec<&str> {
    released
        .outcomes
        .iter()
        .map(|outcome| outcome.id.as_str())
        .collect()
}

/// A release asked while a turn runs hands back what was ready, and not the run it stopped.
#[tokio::test(start_paused = true)]
async fn a_release_asked_while_a_turn_runs_hands_back_what_was_ready_and_not_the_run_it_stops() {
    let reached = Arc::new(Notify::new());
    let waits = WaitsToBeStopped {
        reached: Arc::clone(&reached),
        stopped: Arc::new(Notify::new()),
    };
    let (session, running, ready) = releasing_mid_turn(Arc::new(waits), &reached).await;
    let released = within(session.handle.release(Undelivered::HandBack))
        .await
        .expect("released");
    assert_eq!(handed_back(&released), [ready.as_str()]);
    assert!(!delivered(&session.store, &running).await);
}

/// A second release that asks for the outcomes while the session already closes is answered, as
/// the first is, with what was ready, and not the run the first stopped. The run does not end at
/// its stop, so the session closes at the run's grace and no sooner: a session whose turn and runs
/// have ended closes with a release it has not read yet answered as one that came after.
#[tokio::test(start_paused = true)]
async fn a_second_release_asking_for_the_outcomes_leaves_out_the_run_the_first_stopped() {
    let reached = Arc::new(Notify::new());
    let gate = Gate {
        reached: Arc::clone(&reached),
        open: Arc::new(Notify::new()),
    };
    let (session, running, ready) = releasing_mid_turn(Arc::new(gate), &reached).await;
    let first = session.handle.release(Undelivered::Stay);
    let second = session.handle.release(Undelivered::HandBack);
    for released in [within(first).await, within(second).await] {
        assert_eq!(handed_back(&released.expect("released")), [ready.as_str()]);
    }
    assert!(!delivered(&session.store, &running).await);
}

// What a claimed or put-back outcome tells.

/// Each record of the task `task` told among `seen`, in order.
fn told_of_task(seen: &[Arc<Event>], task: &str) -> Vec<BackgroundTask> {
    seen.iter()
        .filter_map(|event| match &**event {
            Event::Task(told) if told.id == task => Some(told.clone()),
            _ => None,
        })
        .collect()
}

/// Whether each record of the task `task` told among `seen` says it was delivered, in order.
fn delivered_as_told(seen: &[Arc<Event>], task: &str) -> Vec<bool> {
    told_of_task(seen, task)
        .iter()
        .map(|told| told.delivered_at.is_some())
        .collect()
}

/// What the subscription is handed up to the session's close, the close included.
async fn until_closed(subscription: &mut Subscription) -> Vec<Arc<Event>> {
    let mut seen = Vec::new();
    loop {
        let event = next(subscription).await.event;
        let closed = matches!(&*event, Event::Closed);
        seen.push(event);
        if closed {
            return seen;
        }
    }
}

/// A gate tool, and a script whose first round calls it and whose second says `words`.
fn gated(words: &str) -> (Arc<Gate>, Vec<Vec<MockEvent>>) {
    let gate = Arc::new(Gate {
        reached: Arc::new(Notify::new()),
        open: Arc::new(Notify::new()),
    });
    let rounds = vec![
        tool_round(vec![call("g1", "gate", serde_json::json!({}))]),
        text_round(words),
    ];
    (gate, rounds)
}

/// Whether `event` is the row of a message whose report names the task `task`.
fn reports(event: &Event, task: &str) -> bool {
    matches!(event, Event::Recorded(Recorded { row: Row::Message { body, .. }, .. })
        if body.content.iter().any(|block| matches!(block,
            ContentBlock::BackgroundReport { task_ids, .. } if task_ids.iter().any(|id| id == task))))
}

/// An outcome a turn opens with is told as delivered once, by the save of the opening that
/// carries its report: after the turn's start, and ahead of the row that reports it.
#[tokio::test(start_paused = true)]
async fn an_outcome_a_turn_opens_with_is_told_delivered_ahead_of_the_row_that_reports_it() {
    let session = Setup::new(vec![text_round("noted")])
        .with_background()
        .open()
        .await;
    let row = session.row.expect("the row");
    let task = finished_outcome(&session.store, row).await;
    let mut events = watch(&session.handle).await;
    within(session.handle.start(says("and?")))
        .await
        .expect("admitted");
    let (seen, _) = until_ended(&mut events).await;
    let told = seen
        .iter()
        .position(|event| {
            matches!(&**event, Event::Task(told) if told.id == task && told.delivered_at.is_some())
        })
        .unwrap_or_else(|| panic!("the delivery is told: {seen:?}"));
    let started = seen
        .iter()
        .position(|event| is_started(event))
        .expect("the turn started");
    let reported = seen
        .iter()
        .position(|event| reports(event, &task))
        .unwrap_or_else(|| panic!("the opening that reports it is published: {seen:?}"));
    assert!(
        started < told && told < reported,
        "told with the opening's save: {seen:?}"
    );
    assert_eq!(delivered_as_told(&seen, &task), vec![true], "{seen:?}");
}

/// A prompt that carries an outcome, joined by an interrupt that cut its reply before a word,
/// tells the outcome once: the joined message carries the report again and tells nothing.
#[tokio::test(start_paused = true)]
async fn a_prompt_an_interrupt_joins_tells_its_outcomes_once() {
    let first = CancellationToken::new();
    let second = CancellationToken::new();
    let session = Setup::new(vec![holding(&first), held(&second)])
        .with_background()
        .open()
        .await;
    let row = session.row.expect("the row");
    let task = finished_outcome(&session.store, row).await;
    let mut events = watch(&session.handle).await;
    within(session.handle.start(says("start")))
        .await
        .expect("admitted");
    requests_reach(&session.provider, 1).await;
    within(session.handle.enqueue(NewInboxItem {
        class: meka_base::conversation::InboxClass::Interrupt,
        source: Some("peer".to_string()),
        body: "stop and read this".to_string(),
        key: None,
    }))
    .await
    .expect("left");
    let mut seen = seen_until(&mut events, |event| says_words(event, "partial")).await;
    assert!(
        seen.iter().any(|event| matches!(
            &**event,
            Event::Recorded(Recorded {
                row: Row::Join { .. },
                ..
            })
        )),
        "the prompt was joined: {seen:?}"
    );
    assert_eq!(
        seen.iter().filter(|event| reports(event, &task)).count(),
        2,
        "the prompt's row and the joined message's both report it: {seen:?}"
    );
    within(session.handle.stop(None)).await.expect("stopped");
    seen.extend(until_ended(&mut events).await.0);
    assert_eq!(
        delivered_as_told(&seen, &task),
        vec![true],
        "told once, as delivered: {seen:?}"
    );
}

/// A prompt to be taken back if unanswered is kept once an interrupt joins an outcome's report
/// onto it, and kept as well when the turn's task dies inside the save that joins it, the store
/// having taken the write: that write delivered the outcome, so the stored prompt is the report's
/// only copy, and the settle of the dead turn leaves it in the conversation.
#[tokio::test(start_paused = true)]
async fn a_prompt_an_outcome_joins_is_kept_when_its_turn_dies_inside_the_save_that_joins_it() {
    let first = CancellationToken::new();
    let session = Setup::new(vec![holding(&first), text_round("later")])
        .with_background()
        .trapped(Trap::at(Spot::RoundsSave, Act::WriteThenDie))
        .open()
        .await;
    let row = session.row.expect("the row");
    let mut events = watch(&session.handle).await;
    within(session.handle.start(withdrawing("start")))
        .await
        .expect("admitted");
    requests_reach(&session.provider, 1).await;
    // Ready only now, so the opening does not carry it: the cut's boundary reads it.
    let task = finished_outcome(&session.store, row).await;
    within(session.handle.enqueue(NewInboxItem {
        class: meka_base::conversation::InboxClass::Interrupt,
        source: Some("peer".to_string()),
        body: "stop and read this".to_string(),
        key: None,
    }))
    .await
    .expect("left");
    let (_, ended) = until_ended(&mut events).await;
    assert_eq!(ended.ending.status, TurnStatus::Failed, "{ended:?}");
    assert!(
        delivered(&session.store, &task).await,
        "the save that joined the report onto the prompt landed, and delivered it"
    );
    assert_eq!(
        reports_in_the_conversation(&session.store, row, &task).await,
        1,
        "the joined prompt stays, with the report"
    );
    assert!(!ended.prompt_withdrawn, "{ended:?}");
}

/// A turn the engine refuses after its opening read what was ready leaves the outcomes ready and
/// tells nothing of them: reading one writes nothing.
#[tokio::test(start_paused = true)]
async fn a_refused_turn_leaves_its_outcomes_ready_and_tells_nothing_of_them() {
    let session = Setup::new(Vec::new())
        .with_background()
        .blind()
        .open()
        .await;
    let row = session.row.expect("the row");
    let task = finished_outcome(&session.store, row).await;
    let mut events = watch(&session.handle).await;
    let refused = within(session.handle.start(showing("look"))).await;
    assert!(refused.is_err(), "a profile that reads no images refuses");
    let released = session.handle.release(Undelivered::Stay);
    let seen = until_closed(&mut events).await;
    within(released).await.expect("released");
    assert!(!seen.iter().any(|event| is_started(event)), "{seen:?}");
    assert_eq!(
        delivered_as_told(&seen, &task),
        Vec::<bool>::new(),
        "its row did not change: {seen:?}"
    );
    assert!(!delivered(&session.store, &task).await);
}

/// A round whose save the store refuses leaves the outcomes its boundary read ready, and tells
/// nothing of them: the save that would have delivered them wrote nothing.
#[tokio::test(start_paused = true)]
async fn a_round_whose_save_fails_leaves_its_outcomes_ready_and_tells_nothing_of_them() {
    let (gate, rounds) = gated("never");
    let session = Setup::new(rounds)
        .tools(vec![Arc::clone(&gate) as Arc<dyn meka_tools::Tool>])
        .with_background()
        .trapped(Trap::at(Spot::RoundsSave, Act::Refuse))
        .open()
        .await;
    let row = session.row.expect("the row");
    let mut events = watch(&session.handle).await;
    within(session.handle.start(says("pass the gate")))
        .await
        .expect("admitted");
    within(gate.reached.notified()).await;
    let task = finished_outcome(&session.store, row).await;
    gate.open.notify_one();
    let (seen, ended) = until_ended(&mut events).await;
    assert_eq!(ended.ending.status, TurnStatus::Failed, "{ended:?}");
    assert_eq!(
        delivered_as_told(&seen, &task),
        Vec::<bool>::new(),
        "its row did not change: {seen:?}"
    );
    assert!(!delivered(&session.store, &task).await);
}

/// A turn whose task is killed once its boundary's take is answered leaves what that take read
/// ready, and tells nothing of it.
#[tokio::test(start_paused = true)]
async fn a_turn_killed_after_its_take_leaves_its_outcomes_ready_and_tells_nothing_of_them() {
    let (gate, rounds) = gated("never");
    let session = Setup::new(rounds)
        .tools(vec![Arc::clone(&gate) as Arc<dyn meka_tools::Tool>])
        .with_background()
        .open()
        .await;
    let row = session.row.expect("the row");
    let mut events = watch(&session.handle).await;
    within(session.handle.start(says("pass the gate")))
        .await
        .expect("admitted");
    within(gate.reached.notified()).await;
    let task = finished_outcome(&session.store, row).await;
    session.handle.abort_after_the_take_for_test();
    // Served in the order sent: once this is answered, the abort waits for the take.
    within(session.handle.status()).await.expect("its status");
    gate.open.notify_one();
    let (seen, ended) = until_ended(&mut events).await;
    assert_eq!(ended.ending.status, TurnStatus::Failed, "{ended:?}");
    assert_eq!(
        delivered_as_told(&seen, &task),
        Vec::<bool>::new(),
        "its row did not change: {seen:?}"
    );
    assert!(!delivered(&session.store, &task).await);
}

/// A release that hands back the outcomes not delivered tells each as claimed, ahead of `Closed`,
/// and hands it back as it is told.
#[tokio::test(start_paused = true)]
async fn a_release_tells_what_it_hands_back_before_closed() {
    let session = Setup::new(Vec::new()).with_background().open().await;
    let row = session.row.expect("the row");
    let task = finished_outcome(&session.store, row).await;
    let mut events = watch(&session.handle).await;
    let released = session.handle.release(Undelivered::HandBack);
    let seen = until_closed(&mut events).await;
    let released = within(released).await.expect("released");
    let told = told_of_task(&seen, &task);
    assert_eq!(
        told.iter()
            .map(|told| told.delivered_at.is_some())
            .collect::<Vec<_>>(),
        vec![true],
        "told as claimed, before the close: {seen:?}"
    );
    assert_eq!(
        released
            .outcomes
            .iter()
            .map(|outcome| (outcome.id.as_str(), outcome.delivered_at))
            .collect::<Vec<_>>(),
        told.iter()
            .map(|told| (told.id.as_str(), told.delivered_at))
            .collect::<Vec<_>>(),
        "handed back as stamped"
    );
}

/// A turn whose task dies inside its round's save, once the store took the round, leaves the
/// outcomes the round carries delivered with it, and its settle tells them so, ahead of the
/// round's row: they are in the conversation, and no later turn reports them again.
#[tokio::test(start_paused = true)]
async fn a_turn_dying_inside_its_rounds_save_tells_what_the_save_delivered() {
    let (gate, rounds) = gated("never");
    let session = Setup::new(rounds)
        .tools(vec![Arc::clone(&gate) as Arc<dyn meka_tools::Tool>])
        .with_background()
        .trapped(Trap::at(Spot::RoundsSave, Act::WriteThenDie))
        .open()
        .await;
    let row = session.row.expect("the row");
    let mut events = watch(&session.handle).await;
    within(session.handle.start(says("pass the gate")))
        .await
        .expect("admitted");
    within(gate.reached.notified()).await;
    let task = finished_outcome(&session.store, row).await;
    gate.open.notify_one();
    let (seen, ended) = until_ended(&mut events).await;
    assert_eq!(ended.ending.status, TurnStatus::Failed, "{ended:?}");
    assert_eq!(
        delivered_as_told(&seen, &task),
        vec![true],
        "delivered with the round: {seen:?}"
    );
    assert!(delivered(&session.store, &task).await);
    let reported = seen
        .iter()
        .position(|event| reports(event, &task))
        .unwrap_or_else(|| panic!("the round the store took is published: {seen:?}"));
    let last_told = seen
        .iter()
        .rposition(|event| matches!(&**event, Event::Task(told) if told.id == task))
        .expect("told");
    assert!(last_told < reported, "told ahead of the row: {seen:?}");
}

/// Whether a message of `row`'s log reports the task `task`.
async fn reported_in_the_log(store: &Store, row: Uuid, task: &str) -> bool {
    format!("{:?}", store.load_events(row).await.expect("the log reads")).contains(task)
}

/// Whether the task `task` is among the outcomes of `row`'s session still to report.
async fn still_to_report(store: &Store, row: Uuid, task: &str) -> bool {
    store
        .background_store()
        .list_undelivered_background_tasks(row)
        .await
        .expect("the outcomes read")
        .iter()
        .any(|waiting| waiting.id == task)
}

/// An outcome a turn opens with is delivered by the save of the opening that reports it, and by
/// nothing ahead of it. Held between the read of the outcome and the turn's row, where a process
/// that dies leaves the store as it stands, the task is not delivered, no message reports it, and
/// whoever opens the session next still has it to report; once the opening is saved, the report
/// and the delivery are in the store together.
#[tokio::test(start_paused = true)]
async fn an_outcome_is_delivered_by_the_save_of_the_opening_that_reports_it_and_not_before() {
    let trap = Trap::at(Spot::TurnsRow, Act::Hold);
    let session = Setup::new(vec![text_round("noted")])
        .with_background()
        .trapped(Arc::clone(&trap))
        .open()
        .await;
    let row = session.row.expect("the row");
    let task = finished_outcome(&session.store, row).await;
    let mut events = watch(&session.handle).await;
    // Sent and not awaited: its answer comes once the engine has admitted the turn.
    let admitted = session.handle.start(says("and?"));
    // The turn has read the outcome and stands ahead of its row: nothing of it is written.
    within(trap.reached.notified()).await;
    assert!(
        !delivered(&session.store, &task).await,
        "held by the turn, and not delivered"
    );
    assert!(!reported_in_the_log(&session.store, row, &task).await);
    assert!(still_to_report(&session.store, row, &task).await);
    trap.open.notify_one();
    within(admitted).await.expect("admitted");
    let (_, ended) = until_ended(&mut events).await;
    assert_eq!(ended.ending.status, TurnStatus::Succeeded, "{ended:?}");
    assert!(reported_in_the_log(&session.store, row, &task).await);
    assert!(delivered(&session.store, &task).await);
    assert!(!still_to_report(&session.store, row, &task).await);
}

/// An outcome a round's boundary takes is delivered by the save of the round that reports it, and
/// by nothing ahead of it: held at that save, the task is still to report.
#[tokio::test(start_paused = true)]
async fn an_outcome_a_round_takes_is_delivered_by_the_round_s_save_and_not_before() {
    let saving = Trap::at(Spot::RoundsSave, Act::Hold);
    let (gate, rounds) = gated("noted");
    let session = Setup::new(rounds)
        .tools(vec![Arc::clone(&gate) as Arc<dyn meka_tools::Tool>])
        .with_background()
        .trapped(Arc::clone(&saving))
        .open()
        .await;
    let row = session.row.expect("the row");
    let mut events = watch(&session.handle).await;
    within(session.handle.start(says("pass the gate")))
        .await
        .expect("admitted");
    within(gate.reached.notified()).await;
    let task = finished_outcome(&session.store, row).await;
    gate.open.notify_one();
    // The boundary has read the outcome and built the round on it; its save waits.
    within(saving.reached.notified()).await;
    assert!(
        !delivered(&session.store, &task).await,
        "held by the turn, and not delivered"
    );
    assert!(still_to_report(&session.store, row, &task).await);
    saving.open.notify_one();
    let (_, ended) = until_ended(&mut events).await;
    assert_eq!(ended.ending.status, TurnStatus::Succeeded, "{ended:?}");
    assert!(reported_in_the_log(&session.store, row, &task).await);
    assert!(delivered(&session.store, &task).await);
}

/// How many blocks of the conversation the store holds for `row` report the task `task`.
async fn reports_in_the_conversation(store: &Store, row: Uuid, task: &str) -> usize {
    store
        .load_conversation(row)
        .await
        .expect("the conversation")
        .conversation
        .as_slice()
        .iter()
        .flat_map(|said| &said.content)
        .filter(|block| {
            matches!(block,
                ContentBlock::BackgroundReport { task_ids, .. }
                    if task_ids.iter().any(|id| id == task))
        })
        .count()
}

/// An opening its turn could not save as it was built is saved once the first reply arrives, and
/// that save delivers the outcomes the opening carries: the conversation reports them once, and
/// the reply's end finds nothing more to carry.
#[tokio::test(start_paused = true)]
async fn an_opening_saved_late_delivers_the_outcomes_it_carries() {
    let session = Setup::new(vec![text_round("noted"), text_round("never asked")])
        .with_background()
        .trapped(Trap::at(Spot::EventSave, Act::Refuse))
        .open()
        .await;
    let row = session.row.expect("the row");
    let task = finished_outcome(&session.store, row).await;
    let mut events = watch(&session.handle).await;
    within(session.handle.start(says("and?")))
        .await
        .expect("admitted");
    let (seen, ended) = until_ended(&mut events).await;
    assert_eq!(ended.ending.status, TurnStatus::Succeeded, "{ended:?}");
    assert!(delivered(&session.store, &task).await);
    assert_eq!(
        reports_in_the_conversation(&session.store, row, &task).await,
        1
    );
    assert_eq!(
        session.provider.streams().len(),
        1,
        "the reply's end read nothing more to carry"
    );
    assert_eq!(delivered_as_told(&seen, &task), vec![true], "{seen:?}");
}

/// A turn that fails with its opening unsaved saves it as it ends, and that save delivers the
/// outcomes the opening carries: the next turn reads the report there, and nothing reports it
/// again.
#[tokio::test(start_paused = true)]
async fn an_opening_saved_as_its_turn_fails_delivers_the_outcomes_it_carries() {
    let session = Setup::new(vec![vec![MockEvent::Fail {
        message: "no".to_string(),
    }]])
    .with_background()
    .trapped(Trap::at(Spot::EventSave, Act::Refuse))
    .open()
    .await;
    let row = session.row.expect("the row");
    let task = finished_outcome(&session.store, row).await;
    let mut events = watch(&session.handle).await;
    within(session.handle.start(says("and?")))
        .await
        .expect("admitted");
    let (seen, ended) = until_ended(&mut events).await;
    assert_eq!(ended.ending.status, TurnStatus::Failed, "{ended:?}");
    assert!(delivered(&session.store, &task).await);
    assert_eq!(
        reports_in_the_conversation(&session.store, row, &task).await,
        1
    );
    assert!(!still_to_report(&session.store, row, &task).await);
    assert_eq!(delivered_as_told(&seen, &task), vec![true], "{seen:?}");
}

/// A turn whose task dies with its opening unsaved has its settle save the opening, and that save
/// delivers the outcomes it carries, told once.
#[tokio::test(start_paused = true)]
async fn an_opening_saved_by_the_settle_of_a_dead_turn_delivers_the_outcomes_it_carries() {
    let gate = CancellationToken::new();
    let session = Setup::new(vec![holding(&gate)])
        .with_background()
        .trapped(Trap::at(Spot::EventSave, Act::Refuse))
        .open()
        .await;
    let row = session.row.expect("the row");
    let task = finished_outcome(&session.store, row).await;
    let mut events = watch(&session.handle).await;
    within(session.handle.start(says("and?")))
        .await
        .expect("admitted");
    requests_reach(&session.provider, 1).await;
    session.handle.abort_turn_for_test();
    let (seen, ended) = until_ended(&mut events).await;
    assert_eq!(ended.ending.status, TurnStatus::Failed, "{ended:?}");
    assert!(delivered(&session.store, &task).await);
    assert_eq!(
        reports_in_the_conversation(&session.store, row, &task).await,
        1
    );
    assert_eq!(
        delivered_as_told(&seen, &task),
        vec![true],
        "told once: {seen:?}"
    );
}

/// An opening on outcomes alone whose save is refused ends its turn there, with no request made:
/// the turn fails, the outcome is ready as it was, and a wake that finds it ready opens a turn
/// that ends the same way. More saves are refused than the turns make, so no opening is saved
/// however many saves a turn tries.
#[tokio::test(start_paused = true)]
async fn an_opening_on_outcomes_alone_that_no_save_takes_is_not_asked_of_the_provider() {
    let refused: Vec<(Spot, Act)> = (0..9).map(|_| (Spot::EventSave, Act::Refuse)).collect();
    let session = Setup::new(vec![
        text_round("one"),
        text_round("two"),
        text_round("three"),
    ])
    .with_background()
    .trapped(Trap::all(&refused))
    .open()
    .await;
    let row = session.row.expect("the row");
    let task = finished_outcome(&session.store, row).await;
    let mut events = watch(&session.handle).await;
    let mut asked = Vec::new();
    for _ in 0..3 {
        session.handle.wake();
        let (_, ended) = until_ended(&mut events).await;
        assert_eq!(ended.ending.status, TurnStatus::Failed, "{ended:?}");
        assert!(!delivered(&session.store, &task).await);
        assert!(still_to_report(&session.store, row, &task).await);
        assert_eq!(
            reports_in_the_conversation(&session.store, row, &task).await,
            0
        );
        asked.push(session.provider.streams().len());
    }
    assert_eq!(asked, vec![0, 0, 0], "requests made after each wake");
}

/// The same on a store that reads and takes no write, as one on a full disk does: every table of
/// a store on disk refuses its writes from the moment the outcome is ready. Each wake opens a
/// turn that fails with no request made, and the outcome stays ready.
#[tokio::test(start_paused = true)]
async fn an_outcome_ready_on_a_store_that_takes_no_write_is_asked_of_the_provider_at_no_wake() {
    let temp = tempfile::tempdir().expect("tempdir");
    let path = temp.path().join("meka.db");
    let store = Store::open(
        &path,
        &Default::default(),
        Clock::following_tokio_for_test(start_of_the_tests()),
    )
    .await
    .expect("a store on disk");
    let row = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("a session");
    let session = Setup::new(vec![
        text_round("one"),
        text_round("two"),
        text_round("three"),
    ])
    .with_background()
    .reopened(&store, row)
    .open()
    .await;
    let task = finished_outcome(&session.store, row).await;
    {
        let other = rusqlite::Connection::open(&path).expect("a second connection");
        let tables: Vec<String> = other
            .prepare(
                "SELECT name FROM sqlite_master WHERE type = 'table' \
                 AND sql NOT LIKE 'CREATE VIRTUAL%' AND name NOT LIKE 'sqlite_%' \
                 AND name NOT LIKE '%_fts%'",
            )
            .expect("the tables")
            .query_map([], |row| row.get(0))
            .expect("read")
            .collect::<rusqlite::Result<_>>()
            .expect("named");
        for table in tables {
            for write in ["INSERT", "UPDATE", "DELETE"] {
                other
                    .execute_batch(&format!(
                        "CREATE TRIGGER full_{table}_{write} BEFORE {write} ON {table} \
                         BEGIN SELECT RAISE(ABORT, 'database or disk is full'); END;"
                    ))
                    .expect("a table that takes no write");
            }
        }
    }
    let mut events = watch(&session.handle).await;
    let mut asked = Vec::new();
    for _ in 0..3 {
        session.handle.wake();
        let (_, ended) = until_ended(&mut events).await;
        assert_eq!(ended.ending.status, TurnStatus::Failed, "{ended:?}");
        assert!(!delivered(&session.store, &task).await);
        assert!(still_to_report(&session.store, row, &task).await);
        asked.push(session.provider.streams().len());
    }
    assert_eq!(asked, vec![0, 0, 0], "requests made after each wake");
}

/// An outcome an unsaved opening carries is read again by the cut an interrupt makes of the
/// first request, since nothing has delivered it yet, and is left out of what the cut carries:
/// the opening holds it. The opening's save delivers it, and the conversation reports it once.
#[tokio::test(start_paused = true)]
async fn an_outcome_an_unsaved_opening_carries_is_not_carried_again_by_a_cut() {
    let first = CancellationToken::new();
    let session = Setup::new(vec![holding(&first), text_round("answered")])
        .with_background()
        .trapped(Trap::at(Spot::EventSave, Act::Refuse))
        .open()
        .await;
    let row = session.row.expect("the row");
    let task = finished_outcome(&session.store, row).await;
    let mut events = watch(&session.handle).await;
    within(session.handle.start(says("go")))
        .await
        .expect("admitted");
    requests_reach(&session.provider, 1).await;
    let interrupting = NewInboxItem {
        class: meka_base::conversation::InboxClass::Interrupt,
        ..followup("stop and read this")
    };
    within(session.handle.enqueue(interrupting))
        .await
        .expect("enqueued mid-turn");
    let (seen, ended) = until_ended(&mut events).await;
    assert_eq!(ended.ending.status, TurnStatus::Succeeded, "{ended:?}");
    assert!(sent(&session.provider, "stop and read this"));
    assert!(delivered(&session.store, &task).await);
    assert_eq!(
        reports_in_the_conversation(&session.store, row, &task).await,
        1
    );
    assert_eq!(delivered_as_told(&seen, &task), vec![true], "{seen:?}");
}

/// An outcome a round's boundary takes is told as delivered ahead of the row that carries its
/// report.
#[tokio::test(start_paused = true)]
async fn an_outcome_a_round_takes_is_told_before_its_row() {
    let (gate, rounds) = gated("noted");
    let session = Setup::new(rounds)
        .tools(vec![Arc::clone(&gate) as Arc<dyn meka_tools::Tool>])
        .with_background()
        .open()
        .await;
    let row = session.row.expect("the row");
    let mut events = watch(&session.handle).await;
    within(session.handle.start(says("pass the gate")))
        .await
        .expect("admitted");
    within(gate.reached.notified()).await;
    let task = finished_outcome(&session.store, row).await;
    gate.open.notify_one();
    let (seen, ended) = until_ended(&mut events).await;
    assert_eq!(ended.ending.status, TurnStatus::Succeeded, "{ended:?}");
    let told = seen
        .iter()
        .position(|event| {
            matches!(&**event, Event::Task(told) if told.id == task && told.delivered_at.is_some())
        })
        .unwrap_or_else(|| panic!("the delivery is told: {seen:?}"));
    let reported = seen
        .iter()
        .position(|event| reports(event, &task))
        .unwrap_or_else(|| panic!("the row that reports it is published: {seen:?}"));
    assert!(told < reported, "told ahead of the row: {seen:?}");
}

/// An outcome read for a turn's opening whose task dies before it reads the answer stays ready,
/// with nothing told of it.
#[tokio::test(start_paused = true)]
async fn an_outcome_read_for_an_opening_whose_task_dies_before_it_reads_the_answer_stays_ready() {
    let session = Setup::new(vec![text_round("noted")])
        .with_background()
        .open()
        .await;
    let row = session.row.expect("the row");
    let task = finished_outcome(&session.store, row).await;
    let mut events = watch(&session.handle).await;
    session.handle.abort_after_the_take_for_test();
    let refused = within(session.handle.start(says("and?"))).await;
    assert!(
        refused.is_err(),
        "a turn whose task died before its row is refused: {refused:?}"
    );
    let released = session.handle.release(Undelivered::Stay);
    let seen = until_closed(&mut events).await;
    within(released).await.expect("released");
    assert_eq!(
        delivered_as_told(&seen, &task),
        Vec::<bool>::new(),
        "its row did not change: {seen:?}"
    );
    assert!(!delivered(&session.store, &task).await, "ready still");
}

/// An outcome waits for a turn that can start: a wake of a session whose turn cannot start, its
/// required MCP server down, claims nothing and tells nothing.
#[tokio::test(start_paused = true)]
async fn an_opening_that_cannot_start_claims_nothing() {
    let session = Setup::new(Vec::new())
        .with_background()
        .gated_by_a_server_down()
        .open()
        .await;
    let row = session.row.expect("the row");
    let task = finished_outcome(&session.store, row).await;
    let mut events = watch(&session.handle).await;
    session.handle.wake();
    // Served once the refusal is settled: the mailbox is not read while the engine admits.
    let status = within(session.handle.status()).await.expect("status");
    assert_eq!(status.state, SessionState::Idle);
    let released = session.handle.release(Undelivered::Stay);
    let seen = until_closed(&mut events).await;
    within(released).await.expect("released");
    assert!(session.provider.streams().is_empty());
    assert_eq!(
        delivered_as_told(&seen, &task),
        Vec::<bool>::new(),
        "nothing claimed, nothing told: {seen:?}"
    );
    assert!(!delivered(&session.store, &task).await, "still waiting");
}

/// How long the tests of the MCP grace wait for a server still connecting.
const MCP_GRACE: Duration = Duration::from_secs(10);

/// With background work on, a turn waits its MCP grace once: the claim of the outcomes it would
/// carry waits for a server still connecting, and the turn's own admission checks the servers
/// without waiting a second time.
#[tokio::test(start_paused = true)]
async fn a_turn_with_background_work_waits_the_mcp_grace_once() {
    let session = Setup::new(vec![text_round("done")])
        .with_background()
        .waiting_on_a_server_for(MCP_GRACE)
        .open()
        .await;
    let asked = tokio::time::Instant::now();
    within(session.handle.start(says("go")))
        .await
        .expect("the turn starts");
    let waited = asked.elapsed();
    assert!(
        waited >= MCP_GRACE && waited < MCP_GRACE * 2,
        "one grace before the turn started: {waited:?}"
    );
}

/// A stop while a turn's task waits its MCP grace in the claim of the outcomes the turn would
/// carry ends the turn at once: nothing is claimed, and the turn's own admission refuses it before
/// anything is written for it.
#[tokio::test(start_paused = true)]
async fn a_stop_during_the_claims_mcp_grace_ends_the_turn_with_nothing_claimed_or_written() {
    let (mut parts, store, provider, row, _mcp, _reports) =
        Setup::new(vec![text_round("never asked")])
            .with_background()
            .waiting_on_a_server_for(MCP_GRACE)
            .parts()
            .await;
    let row = row.expect("the row");
    let task = finished_outcome(&store, row).await;
    let cancellation = TurnCancellation::new();
    let begun = Begun {
        prepared: Prepared::Input(
            meka_agent::TurnInput::from_parts("go".to_string(), Vec::new()).expect("a prompt"),
        ),
        id: Uuid::new_v4(),
        held: false,
        work: None,
        ledger: TurnLedger::default(),
        hold: None,
    };
    let asked = tokio::time::Instant::now();
    let ((_, ran), ()) = within(async {
        tokio::join!(
            run_turn(
                Arc::clone(&parts.agent),
                Arc::clone(&parts.arrivals),
                store.clone(),
                Some(Conversation::new()),
                begun,
                cancellation.clone(),
            ),
            async {
                tokio::time::sleep(MCP_GRACE / 2).await;
                cancellation.cancel(CancelReason::Client);
            }
        )
    })
    .await;
    assert!(matches!(ran, Err(MekaError::Interrupted)), "{ran:?}");
    assert_eq!(asked.elapsed(), MCP_GRACE / 2, "the stop ended the wait");
    assert!(
        !std::iter::from_fn(|| parts.reports.try_recv().ok())
            .any(|report| matches!(report, Report::Claim(_))),
        "nothing was claimed"
    );
    assert!(!delivered(&store, &task).await, "the outcome still waits");
    assert!(provider.streams().is_empty(), "nothing was asked");
    assert!(
        store
            .turn_store()
            .load_turns_for_test(row)
            .await
            .expect("turns")
            .is_empty(),
        "no turn row"
    );
    assert!(
        store.load_events(row).await.expect("events").is_empty(),
        "no message"
    );
}

/// An item is refused for a session whose row is not written yet: an item belongs to a row.
#[tokio::test(start_paused = true)]
async fn an_item_for_a_session_not_stored_yet_is_refused() {
    let session = Setup::new(Vec::new()).unwritten().open().await;
    let refused = within(session.handle.enqueue(followup("hello"))).await;
    assert!(
        matches!(refused, Err(MekaError::SessionNotStored)),
        "{refused:?}"
    );
    assert_eq!(
        refused.err().map(|refused| refused.kind()),
        Some(meka_base::error::ErrorKind::SessionNotFound)
    );
}

/// A withdrawal takes back an item that waits, published, and is refused as the store answers
/// for one that is another session's, one already taken back, and one already in the
/// conversation.
#[tokio::test(start_paused = true)]
async fn a_withdrawal_takes_back_what_waits_and_is_refused_for_the_rest() {
    let session = Setup::new(Vec::new()).serving_nothing().open().await;
    let row = session.row.expect("the row");
    let mut events = watch(&session.handle).await;
    let waits = within(session.handle.enqueue(followup("hello")))
        .await
        .expect("enqueued")
        .item
        .id;
    let taken = within(session.handle.withdraw(waits))
        .await
        .expect("taken back");
    assert_eq!(taken.state(), InboxState::Withdrawn);
    assert!(inbox_changes(&waiting(&mut events)).contains(&(
        waits,
        Some(InboxState::Pending),
        InboxState::Withdrawn
    )));
    let again = within(session.handle.withdraw(waits)).await;
    assert!(
        matches!(again, Err(MekaError::InboxItemNotOpen { item }) if item == waits),
        "{again:?}"
    );
    assert_eq!(
        again.err().map(|refused| refused.kind()),
        Some(meka_base::error::ErrorKind::NotFound)
    );
    let elsewhere = session
        .store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("another session");
    let theirs = left_for(
        &session.store,
        elsewhere,
        meka_base::conversation::InboxClass::Followup,
    )
    .await;
    let refused = within(session.handle.withdraw(theirs)).await;
    assert!(
        matches!(refused, Err(MekaError::InboxItemNotOpen { item }) if item == theirs),
        "{refused:?}"
    );
    assert_eq!(
        item(&session.store, theirs).await.state(),
        InboxState::Pending
    );
    let appended = left_for(
        &session.store,
        row,
        meka_base::conversation::InboxClass::Followup,
    )
    .await;
    session
        .store
        .save_events_atomic_marking_inbox(
            row,
            vec![LogEvent::Append(Message::user("carried"))],
            &[appended],
            None,
        )
        .await
        .expect("appended");
    let refused = within(session.handle.withdraw(appended)).await;
    assert!(
        matches!(refused, Err(MekaError::InboxItemAppended { item }) if item == appended),
        "{refused:?}"
    );
    assert_eq!(
        refused.err().map(|refused| refused.kind()),
        Some(meka_base::error::ErrorKind::InboxAppended)
    );
}

/// A cancel of a task or of a schedule that is another session's is refused as not found, and the
/// task runs on and the schedule stays: an id cannot reach across sessions.
#[tokio::test(start_paused = true)]
async fn a_cancel_of_another_session_s_task_or_schedule_is_refused_and_changes_nothing() {
    let session = Setup::new(Vec::new()).serving_nothing().open().await;
    let elsewhere = session
        .store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("another session");
    let task = meka_base::task::BackgroundTask {
        id: Uuid::new_v4().to_string(),
        session_id: elsewhere,
        tool: "shell_execute".to_string(),
        label: "a long build".to_string(),
        status: meka_base::task::TaskStatus::Running,
        outcome: None,
        scratchpad_entry: None,
        started_at: start_of_the_tests(),
        finished_at: None,
        announced_at: None,
        delivered_at: None,
        subagent_id: None,
    };
    let background = session.store.background_store();
    background
        .start_background_task(&task)
        .await
        .expect("started");
    let refused = within(session.handle.cancel_run(task.id.clone())).await;
    assert!(
        matches!(&refused, Err(MekaError::TaskNotFound { task: named }) if *named == task.id),
        "{refused:?}"
    );
    let running = background
        .background_task_by_id(&task.id)
        .await
        .expect("the task reads")
        .expect("the task");
    assert_eq!(running.status, meka_base::task::TaskStatus::Running);
    fire_next(&session.store, elsewhere).await;
    let schedule = session
        .store
        .schedule_store()
        .list_schedules(elsewhere)
        .await
        .expect("listed")
        .into_iter()
        .next()
        .expect("a schedule")
        .id;
    let refused = within(session.handle.cancel_schedule(schedule.clone())).await;
    assert!(
        matches!(&refused, Err(MekaError::ScheduleNotFound { id }) if *id == schedule),
        "{refused:?}"
    );
    assert_eq!(
        session
            .store
            .schedule_store()
            .list_schedules(elsewhere)
            .await
            .expect("listed")
            .len(),
        1,
        "the schedule stays"
    );
}

/// The words of the item `id`, when `row`'s conversation holds them.
async fn in_the_conversation(store: &Store, row: Uuid, id: Uuid) -> bool {
    store
        .load_conversation(row)
        .await
        .expect("the conversation")
        .conversation
        .as_slice()
        .iter()
        .flat_map(|said| &said.content)
        .any(
            |block| matches!(block, ContentBlock::Inbox { item_id: Some(item), .. } if *item == id),
        )
}

/// Whether a request the provider was sent says `words` anywhere in its messages.
fn sent(provider: &MockProvider, words: &str) -> bool {
    format!("{:?}", provider.streams()).contains(words)
}

/// What became of `id`, an item taken back between a turn's read of it and the save that would
/// have carried it: it stays withdrawn, with no stamp beside the withdrawal, in no message of the
/// conversation, and the one change told of it is the withdrawal.
async fn assert_taken_back_and_not_carried(session: &Opened, id: Uuid, seen: &[Arc<Event>]) {
    let row = session.row.expect("the row");
    let after = item(&session.store, id).await;
    assert_eq!(
        (after.state(), after.appended_at, after.delivered_at),
        (InboxState::Withdrawn, None, None),
        "{after:?}"
    );
    assert!(!in_the_conversation(&session.store, row, id).await);
    let told: Vec<_> = inbox_changes(seen)
        .into_iter()
        .filter(|(changed, was, _)| *changed == id && was.is_some())
        .collect();
    assert_eq!(
        told,
        vec![(id, Some(InboxState::Pending), InboxState::Withdrawn)],
        "{seen:?}"
    );
}

/// An item taken back between an opening's read of the inbox and the save of the message built on
/// it is not carried: the withdrawal is answered as made, and the turn, left with nothing to open
/// on, ends as one that opened on nothing, with no request sent.
#[tokio::test(start_paused = true)]
async fn an_item_taken_back_as_its_turn_s_opening_is_saved_is_not_carried() {
    let saving = Trap::at(Spot::EventSave, Act::Hold);
    let session = Setup::new(vec![text_round("read it")])
        .trapped(Arc::clone(&saving))
        .open()
        .await;
    let row = session.row.expect("the row");
    let id = left_for(
        &session.store,
        row,
        meka_base::conversation::InboxClass::Followup,
    )
    .await;
    let mut events = watch(&session.handle).await;
    session.handle.wake();
    // The opening has read the item and built its message on it; its save waits.
    within(saving.reached.notified()).await;
    let taken = within(session.handle.withdraw(id))
        .await
        .expect("taken back");
    assert_eq!(taken.state(), InboxState::Withdrawn);
    saving.open.notify_one();
    let (seen, ended) = until_ended(&mut events).await;
    assert_eq!(
        ended.ending.status,
        TurnStatus::Canceled,
        "it opened on nothing"
    );
    assert!(session.provider.streams().is_empty(), "nothing was sent");
    assert_taken_back_and_not_carried(&session, id, &seen).await;
}

/// The same instant under a person's prompt: the opening is saved again without the item taken
/// back, and the turn runs on the words alone.
#[tokio::test(start_paused = true)]
async fn an_opening_is_saved_again_without_an_item_taken_back_as_it_was_saved() {
    let saving = Trap::at(Spot::EventSave, Act::Hold);
    let session = Setup::new(vec![text_round("read it")])
        .trapped(Arc::clone(&saving))
        .open()
        .await;
    let row = session.row.expect("the row");
    let id = left_for(
        &session.store,
        row,
        meka_base::conversation::InboxClass::Followup,
    )
    .await;
    let mut events = watch(&session.handle).await;
    let admitted = session.handle.start(says("the words typed"));
    within(saving.reached.notified()).await;
    // From another process, which writes the store with no word to the session.
    session
        .store
        .inbox_store()
        .withdraw(id, None, None)
        .await
        .expect("taken back");
    saving.open.notify_one();
    within(admitted).await.expect("admitted");
    let (seen, ended) = until_ended(&mut events).await;
    assert_eq!(ended.ending.status, TurnStatus::Succeeded);
    assert!(sent(&session.provider, "the words typed"));
    assert!(!sent(&session.provider, "a word from a peer"));
    let after = item(&session.store, id).await;
    assert_eq!(
        (after.state(), after.appended_at, after.delivered_at),
        (InboxState::Withdrawn, None, None)
    );
    assert!(!in_the_conversation(&session.store, row, id).await);
    assert!(
        inbox_changes(&seen)
            .iter()
            .all(|(changed, ..)| *changed != id),
        "the session tells nothing of it: {seen:?}"
    );
}

/// A schedule's fire is taken back as any item is. A turn opens on a fire, and its schedule is
/// canceled between the opening's read and its save, which withdraws the fire: the save refuses
/// to carry it, the turn is left with nothing to open on and ends as one that opened on nothing,
/// no request is made, and the fire stays withdrawn with no stamp beside the withdrawal.
#[tokio::test(start_paused = true)]
async fn a_fire_whose_schedule_is_canceled_as_its_opening_is_saved_is_not_carried() {
    let saving = Trap::at(Spot::EventSave, Act::Hold);
    let session = Setup::new(vec![text_round("read it")])
        .trapped(Arc::clone(&saving))
        .open()
        .await;
    let row = session.row.expect("the row");
    let fire = fire_next(&session.store, row).await;
    let schedule = session
        .store
        .schedule_store()
        .list_schedules(row)
        .await
        .expect("listed")
        .into_iter()
        .next()
        .expect("the schedule")
        .id;
    let mut events = watch(&session.handle).await;
    session.handle.wake();
    within(saving.reached.notified()).await;
    within(session.handle.cancel_schedule(schedule))
        .await
        .expect("canceled");
    saving.open.notify_one();
    let (seen, ended) = until_ended(&mut events).await;
    assert_eq!(
        ended.ending.status,
        TurnStatus::Canceled,
        "it opened on nothing: {ended:?}"
    );
    assert!(session.provider.streams().is_empty(), "nothing was sent");
    let after = item(&session.store, fire.item_id).await;
    assert_eq!(
        (after.state(), after.appended_at, after.delivered_at),
        (InboxState::Withdrawn, None, None)
    );
    assert!(
        !format!(
            "{:?}",
            session.store.load_events(row).await.expect("the log reads")
        )
        .contains("check the build"),
        "no message carries the fire"
    );
    let told = changes_of(&seen, fire.item_id);
    assert_eq!(
        told.last().map(|(_, state)| *state),
        Some(InboxState::Withdrawn),
        "{told:?}"
    );
}

/// An item taken back between a tool round's read of what arrived and the round's save is not
/// carried: the results message is saved again without it, keeping its results, and the next
/// request holds them and not the item.
#[tokio::test(start_paused = true)]
async fn an_item_taken_back_as_a_tool_round_is_saved_is_not_carried() {
    let saving = Trap::at(Spot::RoundsSave, Act::Hold);
    let reached = Arc::new(Notify::new());
    let open = Arc::new(Notify::new());
    let session = Setup::new(vec![
        tool_round(vec![call("call-1", "gate", serde_json::json!({}))]),
        text_round("done"),
    ])
    .tools(vec![Arc::new(Gate {
        reached: Arc::clone(&reached),
        open: Arc::clone(&open),
    })])
    .trapped(Arc::clone(&saving))
    .open()
    .await;
    let mut events = watch(&session.handle).await;
    within(session.handle.start(says("go")))
        .await
        .expect("admitted");
    within(reached.notified()).await;
    let steer = NewInboxItem {
        class: meka_base::conversation::InboxClass::Steer,
        ..followup("and this")
    };
    let id = within(session.handle.enqueue(steer))
        .await
        .expect("enqueued mid-turn")
        .item
        .id;
    open.notify_one();
    // The round's boundary has read the steer and built the results message on it.
    within(saving.reached.notified()).await;
    let taken = within(session.handle.withdraw(id))
        .await
        .expect("taken back");
    assert_eq!(taken.state(), InboxState::Withdrawn);
    saving.open.notify_one();
    let (seen, ended) = until_ended(&mut events).await;
    assert_eq!(ended.ending.status, TurnStatus::Succeeded);
    let last = session.provider.streams().last().expect("asked").clone();
    assert!(
        last.messages
            .iter()
            .flat_map(|message| &message.content)
            .any(|block| matches!(block,
                ContentBlock::ToolResult { tool_use_id, .. } if tool_use_id == "call-1")),
        "the round keeps its result"
    );
    assert!(!sent(&session.provider, "and this"));
    assert_taken_back_and_not_carried(&session, id, &seen).await;
}

/// How many report blocks for `task` the last request carried.
fn reports_in_the_last_request(provider: &MockProvider, task: &str) -> usize {
    provider
        .streams()
        .last()
        .expect("asked")
        .messages
        .iter()
        .flat_map(|message| &message.content)
        .filter(|block| {
            matches!(block,
                ContentBlock::BackgroundReport { task_ids, .. }
                    if task_ids.iter().any(|id| id == task))
        })
        .count()
}

/// A tool round's boundary reads an outcome and a steer, and the steer is taken back as the round
/// is saved: the round built again without it still carries the outcome, once, the save that
/// takes it delivers it, and it is told once.
#[tokio::test(start_paused = true)]
async fn a_round_built_again_without_an_item_taken_back_carries_its_outcome_once() {
    let saving = Trap::at(Spot::RoundsSave, Act::Hold);
    let reached = Arc::new(Notify::new());
    let open = Arc::new(Notify::new());
    let session = Setup::new(vec![
        tool_round(vec![call("call-1", "gate", serde_json::json!({}))]),
        text_round("done"),
        text_round("never asked"),
    ])
    .with_background()
    .tools(vec![Arc::new(Gate {
        reached: Arc::clone(&reached),
        open: Arc::clone(&open),
    })])
    .trapped(Arc::clone(&saving))
    .open()
    .await;
    let row = session.row.expect("the row");
    let mut events = watch(&session.handle).await;
    within(session.handle.start(says("go")))
        .await
        .expect("admitted");
    within(reached.notified()).await;
    let task = finished_outcome(&session.store, row).await;
    let steer = NewInboxItem {
        class: meka_base::conversation::InboxClass::Steer,
        ..followup("and this")
    };
    let id = within(session.handle.enqueue(steer))
        .await
        .expect("enqueued mid-turn")
        .item
        .id;
    open.notify_one();
    within(saving.reached.notified()).await;
    assert!(
        !delivered(&session.store, &task).await,
        "held, not delivered"
    );
    within(session.handle.withdraw(id))
        .await
        .expect("taken back");
    saving.open.notify_one();
    let (seen, ended) = until_ended(&mut events).await;
    assert_eq!(ended.ending.status, TurnStatus::Succeeded, "{ended:?}");
    assert!(!sent(&session.provider, "and this"));
    assert!(delivered(&session.store, &task).await);
    assert_eq!(
        reports_in_the_conversation(&session.store, row, &task).await,
        1
    );
    assert_eq!(reports_in_the_last_request(&session.provider, &task), 1);
    assert_eq!(session.provider.streams().len(), 2, "asked twice in all");
    assert_eq!(delivered_as_told(&seen, &task), vec![true], "{seen:?}");
    assert!(!still_to_report(&session.store, row, &task).await);
}

/// An item taken back between the read at a reply's end and the save of the reply with it is not
/// carried: with nothing else arrived, the reply is saved alone and ends the turn.
#[tokio::test(start_paused = true)]
async fn an_item_taken_back_as_a_reply_s_end_is_saved_leaves_the_reply_to_end_the_turn() {
    let saving = Trap::at(Spot::RoundsSave, Act::Hold);
    let gate = CancellationToken::new();
    let session = Setup::new(vec![held(&gate), text_round("never asked")])
        .trapped(Arc::clone(&saving))
        .open()
        .await;
    let mut events = watch(&session.handle).await;
    within(session.handle.start(says("go")))
        .await
        .expect("admitted");
    requests_reach(&session.provider, 1).await;
    let steer = NewInboxItem {
        class: meka_base::conversation::InboxClass::Steer,
        ..followup("and this")
    };
    let id = within(session.handle.enqueue(steer))
        .await
        .expect("enqueued mid-turn")
        .item
        .id;
    gate.cancel();
    within(saving.reached.notified()).await;
    let taken = within(session.handle.withdraw(id))
        .await
        .expect("taken back");
    assert_eq!(taken.state(), InboxState::Withdrawn);
    saving.open.notify_one();
    let (seen, ended) = until_ended(&mut events).await;
    assert_eq!(ended.ending.status, TurnStatus::Succeeded);
    assert_eq!(
        session.provider.streams().len(),
        1,
        "the turn does not go on for an item it does not carry"
    );
    assert_taken_back_and_not_carried(&session, id, &seen).await;
}

/// An item taken back after the request that carries it was sent, its opening not yet saved, is
/// left as its withdrawal left it: the opening is saved as it was sent, and nothing says the item
/// was appended or delivered.
#[tokio::test(start_paused = true)]
async fn an_item_taken_back_after_its_unsaved_opening_was_sent_stays_withdrawn() {
    let gate = CancellationToken::new();
    let session = Setup::new(vec![held(&gate)])
        .trapped(Trap::at(Spot::EventSave, Act::Refuse))
        .open()
        .await;
    let row = session.row.expect("the row");
    let id = left_for(
        &session.store,
        row,
        meka_base::conversation::InboxClass::Followup,
    )
    .await;
    let mut events = watch(&session.handle).await;
    within(session.handle.start(says("the words typed")))
        .await
        .expect("admitted");
    // The request carries the item, and the opening it rides is in memory alone.
    requests_reach(&session.provider, 1).await;
    assert!(sent(&session.provider, "a word from a peer"));
    let taken = within(session.handle.withdraw(id))
        .await
        .expect("taken back");
    assert_eq!(taken.state(), InboxState::Withdrawn);
    gate.cancel();
    let (seen, ended) = until_ended(&mut events).await;
    assert_eq!(ended.ending.status, TurnStatus::Succeeded, "{ended:?}");
    let after = item(&session.store, id).await;
    assert_eq!(
        (after.state(), after.appended_at, after.delivered_at),
        (InboxState::Withdrawn, None, None),
        "{after:?}"
    );
    assert!(
        in_the_conversation(&session.store, row, id).await,
        "saved as it was sent"
    );
    let told: Vec<_> = inbox_changes(&seen)
        .into_iter()
        .filter(|(changed, was, _)| *changed == id && was.is_some())
        .collect();
    assert_eq!(
        told,
        vec![(id, Some(InboxState::Pending), InboxState::Withdrawn)],
        "{seen:?}"
    );
}

/// An item taken back between the read a nudge makes of what arrived and the save of the reply
/// with its nudge is not carried: the nudge is saved again with nothing behind it, and the next
/// request answers the nudge alone.
#[tokio::test(start_paused = true)]
async fn an_item_taken_back_as_a_nudge_is_saved_is_not_carried() {
    let saving = Trap::at(Spot::RoundsSave, Act::Hold);
    let gate = CancellationToken::new();
    let session = Setup::new(vec![
        vec![
            MockEvent::ThinkingDelta {
                text: "hmm".to_string(),
            },
            MockEvent::Hold { gate: gate.clone() },
            MockEvent::ThinkingComplete { opaque: None },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::EndTurn,
            },
        ],
        text_round("answered"),
    ])
    .trapped(Arc::clone(&saving))
    .open()
    .await;
    let mut events = watch(&session.handle).await;
    within(session.handle.start(says("go")))
        .await
        .expect("admitted");
    requests_reach(&session.provider, 1).await;
    let steer = NewInboxItem {
        class: meka_base::conversation::InboxClass::Steer,
        ..followup("and this")
    };
    let id = within(session.handle.enqueue(steer))
        .await
        .expect("enqueued mid-turn")
        .item
        .id;
    gate.cancel();
    within(saving.reached.notified()).await;
    let taken = within(session.handle.withdraw(id))
        .await
        .expect("taken back");
    assert_eq!(taken.state(), InboxState::Withdrawn);
    saving.open.notify_one();
    let (seen, ended) = until_ended(&mut events).await;
    assert_eq!(ended.ending.status, TurnStatus::Succeeded);
    assert_eq!(session.provider.streams().len(), 2);
    assert!(
        sent(
            &session.provider,
            meka_base::conversation::THINKING_ONLY_NUDGE
        ),
        "the nudge stands"
    );
    assert!(!sent(&session.provider, "and this"));
    assert_taken_back_and_not_carried(&session, id, &seen).await;
}

/// An interrupt taken back between the read that follows its cut and the save of the message that
/// would carry it is not carried: the cut is left with nothing to put in, and the request is made
/// again as it stood.
#[tokio::test(start_paused = true)]
async fn an_interrupt_taken_back_as_its_cut_is_saved_leaves_the_request_to_be_made_again() {
    let saving = Trap::at(Spot::RoundsSave, Act::Hold);
    let gate = CancellationToken::new();
    let session = Setup::new(vec![holding(&gate), text_round("answered")])
        .trapped(Arc::clone(&saving))
        .open()
        .await;
    let mut events = watch(&session.handle).await;
    within(session.handle.start(says("go")))
        .await
        .expect("admitted");
    requests_reach(&session.provider, 1).await;
    let interrupting = NewInboxItem {
        class: meka_base::conversation::InboxClass::Interrupt,
        ..followup("stop and read this")
    };
    let id = within(session.handle.enqueue(interrupting))
        .await
        .expect("enqueued mid-turn")
        .item
        .id;
    // The request is cut for it, and the cut has read it and built its message.
    within(saving.reached.notified()).await;
    let taken = within(session.handle.withdraw(id))
        .await
        .expect("taken back");
    assert_eq!(taken.state(), InboxState::Withdrawn);
    saving.open.notify_one();
    let (seen, ended) = until_ended(&mut events).await;
    assert_eq!(ended.ending.status, TurnStatus::Succeeded);
    assert_eq!(session.provider.streams().len(), 2, "asked again");
    assert!(!sent(&session.provider, "stop and read this"));
    assert_taken_back_and_not_carried(&session, id, &seen).await;
}

/// A request is cut by an interrupt while an outcome is ready, and the interrupt is taken back as
/// the cut's message is saved. What is left to carry is the outcome: the message is saved again
/// with the report alone, which delivers it, and the request is made again with it, once.
#[tokio::test(start_paused = true)]
async fn a_cut_built_again_without_its_interrupt_carries_the_outcome_it_read_once() {
    let saving = Trap::at(Spot::RoundsSave, Act::Hold);
    let gate = CancellationToken::new();
    let session = Setup::new(vec![
        holding(&gate),
        text_round("answered"),
        text_round("never asked"),
    ])
    .with_background()
    .trapped(Arc::clone(&saving))
    .open()
    .await;
    let row = session.row.expect("the row");
    let mut events = watch(&session.handle).await;
    within(session.handle.start(says("go")))
        .await
        .expect("admitted");
    requests_reach(&session.provider, 1).await;
    let task = finished_outcome(&session.store, row).await;
    let interrupting = NewInboxItem {
        class: meka_base::conversation::InboxClass::Interrupt,
        ..followup("stop and read this")
    };
    let id = within(session.handle.enqueue(interrupting))
        .await
        .expect("enqueued mid-turn")
        .item
        .id;
    within(saving.reached.notified()).await;
    within(session.handle.withdraw(id))
        .await
        .expect("taken back");
    saving.open.notify_one();
    let (seen, ended) = until_ended(&mut events).await;
    assert_eq!(ended.ending.status, TurnStatus::Succeeded, "{ended:?}");
    assert!(!sent(&session.provider, "stop and read this"));
    assert!(delivered(&session.store, &task).await);
    assert_eq!(
        reports_in_the_conversation(&session.store, row, &task).await,
        1
    );
    assert_eq!(reports_in_the_last_request(&session.provider, &task), 1);
    assert_eq!(session.provider.streams().len(), 2, "asked again, once");
    assert_eq!(delivered_as_told(&seen, &task), vec![true], "{seen:?}");
}

/// A turn stopped while the model thought, after the provider accepted its request, takes its
/// prompt back and its items with it: the accepted request delivered them, the withdrawal unsays
/// that, and the stop takes them back like any item the turn did not read.
#[tokio::test(start_paused = true)]
async fn the_items_of_a_turn_stopped_while_the_model_thought_are_taken_back() {
    let gate = CancellationToken::new();
    let session = Setup::new(vec![vec![
        MockEvent::ThinkingProgress {
            estimated_tokens: Some(2),
        },
        MockEvent::Hold { gate: gate.clone() },
    ]])
    .open()
    .await;
    let row = session.row.expect("the row");
    let peer = left_for(
        &session.store,
        row,
        meka_base::conversation::InboxClass::Followup,
    )
    .await;
    let mut events = watch(&session.handle).await;
    session.handle.wake();
    let mut seen = seen_until(&mut events, |event| matches!(event, Event::Part(_))).await;
    within(session.handle.stop(None)).await.expect("stopped");
    let (rest, ended) = until_ended(&mut events).await;
    seen.extend(rest);
    assert!(ended.prompt_withdrawn, "the prompt was withdrawn");
    let message = item(&session.store, peer).await;
    assert_eq!(
        (
            message.state(),
            message.delivered_at,
            message.failure.as_deref()
        ),
        (
            InboxState::Withdrawn,
            None,
            Some("the turn opened on it was canceled")
        )
    );
    let changes: Vec<_> = inbox_changes(&seen)
        .into_iter()
        .filter(|(changed, ..)| *changed == peer)
        .map(|(_, was, state)| (was, state))
        .collect();
    assert_eq!(
        changes,
        [
            (Some(InboxState::Pending), InboxState::Appended),
            (Some(InboxState::Appended), InboxState::Delivered),
            (Some(InboxState::Delivered), InboxState::Pending),
            (Some(InboxState::Pending), InboxState::Withdrawn),
        ],
        "each state it went through, and what it was before"
    );
    assert!(!in_the_conversation(&session.store, row, peer).await);
}

/// A turn whose first reply an interrupt cut with nothing kept, and whose next request the
/// upstream failed, takes its prompt back; the item it was opened on, which the first request
/// delivered, is put off like any item of a turn that failed for now.
#[tokio::test(start_paused = true)]
async fn the_items_of_a_turn_that_failed_after_its_first_reply_was_cut_are_put_off() {
    let gate = CancellationToken::new();
    let session = Setup::new(vec![
        vec![
            MockEvent::ThinkingProgress {
                estimated_tokens: Some(2),
            },
            MockEvent::Hold { gate: gate.clone() },
        ],
        vec![MockEvent::FailExhausted {
            message: "down".to_string(),
            resets_after_secs: None,
        }],
        text_round("read it"),
    ])
    .open()
    .await;
    let row = session.row.expect("the row");
    let peer = left_for(
        &session.store,
        row,
        meka_base::conversation::InboxClass::Followup,
    )
    .await;
    let mut events = watch(&session.handle).await;
    session.handle.wake();
    requests_reach(&session.provider, 1).await;
    interrupt(&session).await;
    let (_, ended) = until_ended(&mut events).await;
    assert_eq!(ended.ending.status, TurnStatus::Failed);
    assert!(ended.prompt_withdrawn, "the prompt was withdrawn");
    let message = item(&session.store, peer).await;
    assert_eq!(
        (message.state(), message.delivered_at, message.attempts),
        (InboxState::Pending, None, 1),
        "offered again, and counted as tried"
    );
    assert!(
        message
            .not_before
            .is_some_and(|at| at > session.store.clock().now()),
        "put off: {message:?}"
    );
    assert!(!in_the_conversation(&session.store, row, peer).await);
    // The interrupt was not what the turn was opened on: it waits, and opens the next turn.
    let (_, ended) = until_ended(&mut events).await;
    assert_eq!(ended.ending.status, TurnStatus::Succeeded);
}

// What waits after a turn, and the rules the wake copies.

/// What follows a turn that failed, died or was stopped while an outcome became ready: no turn
/// opens after it, and a later wake opens the outcome's.
async fn the_outcome_waits_for_a_later_wake(
    session: &Opened,
    events: &mut Subscription,
    task: &str,
) {
    let status = within(session.handle.status()).await.expect("status");
    assert_eq!(status.state, SessionState::Idle, "no turn opened after it");
    assert_eq!(session.provider.streams().len(), 1, "one request was sent");
    assert!(!delivered(&session.store, task).await);
    session.handle.wake();
    let (seen, ended) = until_ended(events).await;
    assert!(
        seen.iter().any(|event| matches!(&**event,
            Event::Turn(TurnEvent::Started(opening)) if opening.source == TurnSource::Background)),
        "{seen:?}"
    );
    assert_eq!(ended.ending.status, TurnStatus::Succeeded);
    assert!(delivered(&session.store, task).await);
}

/// After a turn that failed, the wake at its end opens on items only: an outcome that became
/// ready while the turn ran waits for a later wake.
#[tokio::test(start_paused = true)]
async fn after_a_failed_turn_the_outcomes_ready_wait_for_a_later_wake() {
    let gate = CancellationToken::new();
    let session = Setup::new(vec![
        vec![MockEvent::Hold { gate: gate.clone() }, MockEvent::Fail {
            message: "no".to_string(),
        }],
        text_round("noted"),
    ])
    .with_background()
    .open()
    .await;
    let row = session.row.expect("the row");
    let mut events = watch(&session.handle).await;
    within(session.handle.start(says("go")))
        .await
        .expect("admitted");
    requests_reach(&session.provider, 1).await;
    let task = finished_outcome(&session.store, row).await;
    gate.cancel();
    let (_, ended) = until_ended(&mut events).await;
    assert_eq!(ended.ending.status, TurnStatus::Failed);
    the_outcome_waits_for_a_later_wake(&session, &mut events, &task).await;
}

/// After a turn somebody stopped, the wake at its end opens on items only: an outcome that became
/// ready while the turn ran waits for a later wake, since a turn on it right after the stop would
/// undo the stop.
#[tokio::test(start_paused = true)]
async fn after_a_stopped_turn_the_outcomes_ready_wait_for_a_later_wake() {
    let gate = CancellationToken::new();
    let session = Setup::new(vec![holding(&gate), text_round("noted")])
        .with_background()
        .open()
        .await;
    let row = session.row.expect("the row");
    let mut events = watch(&session.handle).await;
    within(session.handle.start(says("go")))
        .await
        .expect("admitted");
    requests_reach(&session.provider, 1).await;
    let task = finished_outcome(&session.store, row).await;
    within(session.handle.stop(None)).await.expect("stopped");
    let (_, ended) = until_ended(&mut events).await;
    assert_eq!(
        (ended.ending.status, ended.ending.reason),
        (TurnStatus::Canceled, Some(CancelReason::Client))
    );
    the_outcome_waits_for_a_later_wake(&session, &mut events, &task).await;
}

/// After a turn whose task died, the wake at its end opens on items only: an outcome that became
/// ready while the turn ran waits for a later wake.
#[tokio::test(start_paused = true)]
async fn after_a_turn_whose_task_died_the_outcomes_ready_wait_for_a_later_wake() {
    let gate = CancellationToken::new();
    let session = Setup::new(vec![holding(&gate), text_round("noted")])
        .with_background()
        .open()
        .await;
    let row = session.row.expect("the row");
    let mut events = watch(&session.handle).await;
    within(session.handle.start(says("go")))
        .await
        .expect("admitted");
    requests_reach(&session.provider, 1).await;
    let task = finished_outcome(&session.store, row).await;
    session.handle.abort_turn_for_test();
    let (_, ended) = until_ended(&mut events).await;
    assert_eq!(ended.ending.status, TurnStatus::Failed);
    the_outcome_waits_for_a_later_wake(&session, &mut events, &task).await;
}

/// The next attempt on items waits the backoff for the attempts made, doubling from ten seconds
/// up to five minutes, or less when the upstream said it would be back sooner; a stated time
/// never lengthens the wait, and one already past still waits the floor.
#[test]
fn an_inbox_retry_waits_the_backoff_or_the_upstreams_sooner_word() {
    assert_eq!(inbox_retry_delay(0, None), Duration::from_secs(10));
    assert_eq!(inbox_retry_delay(1, None), Duration::from_secs(20));
    assert_eq!(inbox_retry_delay(3, None), Duration::from_secs(80));
    assert_eq!(inbox_retry_delay(5, None), Duration::from_secs(300));
    assert_eq!(inbox_retry_delay(20, None), Duration::from_secs(300));
    assert_eq!(
        inbox_retry_delay(5, Some(Duration::from_secs(45))),
        Duration::from_secs(45)
    );
    assert_eq!(
        inbox_retry_delay(0, Some(Duration::from_secs(7_200))),
        Duration::from_secs(10)
    );
    assert_eq!(
        inbox_retry_delay(2, Some(Duration::ZERO)),
        Duration::from_secs(10)
    );
}

/// An item given up on past the ceiling is told the attempts made and the ceiling, or, with no
/// ceiling at all, the setting that says so.
#[test]
fn a_give_up_past_the_ceiling_names_the_attempts_and_the_ceiling() {
    assert_eq!(
        ceiling_reason(3, Duration::from_secs(3_600)),
        "no turn could deliver it in 3 attempt(s) within the retry ceiling of 1 hour"
    );
    assert_eq!(
        ceiling_reason(1, Duration::ZERO),
        "it could not be delivered at once and `[serve] inbox_retry_ceiling` is 0s"
    );
}

/// An item is past the ceiling from its enqueue plus the ceiling on, and a ceiling too long to add
/// leaves it never past rather than failing the arithmetic.
#[test]
fn an_item_is_past_the_ceiling_from_its_enqueue_plus_the_ceiling() {
    let created_at = start_of_the_tests();
    let waits = InboxItem {
        id: Uuid::nil(),
        session_id: Uuid::nil(),
        class: meka_base::conversation::InboxClass::Steer,
        origin: meka_base::inbox::InboxOrigin::Sent { source: None },
        body: "hi".to_string(),
        created_at,
        attempts: 0,
        not_before: None,
        last_error: None,
        appended_at: None,
        delivered_at: None,
        withdrawn_at: None,
        failure: None,
    };
    let hour = Duration::from_secs(3_600);
    assert!(past_ceiling(
        created_at + chrono::Duration::hours(1),
        &waits,
        hour
    ));
    assert!(!past_ceiling(
        created_at + chrono::Duration::minutes(59),
        &waits,
        hour
    ));
    assert!(
        past_ceiling(created_at, &waits, Duration::ZERO),
        "a zero ceiling expires an item at its enqueue"
    );
    assert!(
        !past_ceiling(
            created_at + chrono::Duration::days(365_000),
            &waits,
            Duration::MAX
        ),
        "a ceiling too long to add is not reached in a thousand years"
    );
}

/// Only a failure waiting can change is retried: the upstream's unavailability, a quota refusal,
/// a required MCP server not ready and Meka's own store or disk refusing; a rejected credential,
/// a bad request, a configuration refusal and an overflow fail the items at once.
#[test]
fn only_a_failure_waiting_can_change_is_retried() {
    assert!(inbox_retry_can_help(&MekaError::RetryableProvider {
        message: "529".to_string(),
        retry_after: None,
        server_error_on_completion: false,
    }));
    assert!(inbox_retry_can_help(&MekaError::StreamError(
        "cut".to_string()
    )));
    assert!(inbox_retry_can_help(&MekaError::ProviderExhausted {
        message: "402".to_string(),
        resets_after: None,
    }));
    assert!(inbox_retry_can_help(&MekaError::McpTurnGated {
        servers: vec![("exa".to_string(), "down".to_string())],
    }));
    assert!(inbox_retry_can_help(&MekaError::Database(
        "database is locked".to_string()
    )));
    assert!(inbox_retry_can_help(&MekaError::Io(std::sync::Arc::new(
        std::io::Error::other("no space left on device")
    ))));
    assert!(!inbox_retry_can_help(&MekaError::Provider(
        "401".to_string()
    )));
    assert!(!inbox_retry_can_help(&MekaError::InvalidRequest(
        "bad".to_string()
    )));
    assert!(!inbox_retry_can_help(&MekaError::Config(
        "text-only".to_string()
    )));
    assert!(!inbox_retry_can_help(&MekaError::ContextOverflow(
        "too long".to_string()
    )));
}

/// A key the same sender used before on the session answers the earlier item, says so, and
/// publishes nothing.
#[tokio::test(start_paused = true)]
async fn a_key_used_before_answers_the_earlier_item_and_publishes_nothing() {
    let session = Setup::new(Vec::new()).serving_nothing().open().await;
    let mut events = watch(&session.handle).await;
    let keyed = |body: &str| NewInboxItem {
        key: Some(("token".to_string(), "key-1".to_string())),
        ..followup(body)
    };
    let first = within(session.handle.enqueue(keyed("hello")))
        .await
        .expect("enqueued");
    assert!(!first.replayed);
    assert_eq!(inbox_changes(&waiting(&mut events)), [(
        first.item.id,
        None,
        InboxState::Pending
    )]);
    let again = within(session.handle.enqueue(keyed("hello again")))
        .await
        .expect("answered");
    assert!(again.replayed, "the key was used before");
    assert_eq!(again.item.id, first.item.id, "the earlier item");
    assert_eq!(
        inbox_changes(&waiting(&mut events)),
        [],
        "nothing published"
    );
}

/// A session its process does not serve opens no turn: not at a wake on an item left through
/// another door, and not on one left through its handle, which is still published.
#[tokio::test(start_paused = true)]
async fn a_session_its_process_does_not_serve_opens_no_turn() {
    let session = Setup::new(vec![text_round("never")])
        .serving_nothing()
        .open()
        .await;
    let row = session.row.expect("the row");
    let mut events = watch(&session.handle).await;
    let elsewhere = left_for(
        &session.store,
        row,
        meka_base::conversation::InboxClass::Followup,
    )
    .await;
    session.handle.wake();
    let status = within(session.handle.status()).await.expect("status");
    assert_eq!(status.state, SessionState::Idle, "no turn at the wake");
    let through = within(session.handle.enqueue(followup("hello")))
        .await
        .expect("enqueued")
        .item
        .id;
    let status = within(session.handle.status()).await.expect("status");
    assert_eq!(status.state, SessionState::Idle, "no turn on the handle's");
    for id in [elsewhere, through] {
        assert_eq!(item(&session.store, id).await.state(), InboxState::Pending);
    }
    let published = waiting(&mut events);
    assert_eq!(inbox_changes(&published), [(
        through,
        None,
        InboxState::Pending
    )]);
    assert!(
        !published.iter().any(|event| of_a_turn(event)),
        "{published:?}"
    );
    assert!(session.provider.streams().is_empty());
}

/// The ceiling bounds retrying, not queueing: an item never tried that waited past it opens its
/// turn at a wake.
#[tokio::test(start_paused = true)]
async fn an_item_never_tried_is_not_expired_by_the_ceiling() {
    let session = Setup::new(vec![text_round("read it")]).open().await;
    let row = session.row.expect("the row");
    let id = left_for(
        &session.store,
        row,
        meka_base::conversation::InboxClass::Followup,
    )
    .await;
    tokio::time::advance(CEILING + Duration::from_secs(1)).await;
    let mut events = watch(&session.handle).await;
    session.handle.wake();
    let (_, ended) = until_ended(&mut events).await;
    assert_eq!(ended.ending.status, TurnStatus::Succeeded);
    assert_eq!(
        item(&session.store, id).await.state(),
        InboxState::Delivered
    );
}

/// Only an outcome that wakes a host earns a turn of its own: a canceled task's opens nothing at a
/// wake, and waits for a turn to carry it.
#[tokio::test(start_paused = true)]
async fn a_canceled_tasks_outcome_opens_no_turn_at_a_wake() {
    let session = Setup::new(vec![text_round("noted")])
        .with_background()
        .open()
        .await;
    let row = session.row.expect("the row");
    let task = ended_outcome(&session.store, row, meka_base::task::TaskStatus::Canceled).await;
    session.handle.wake();
    let status = within(session.handle.status()).await.expect("status");
    assert_eq!(status.state, SessionState::Idle);
    assert!(session.provider.streams().is_empty());
    assert!(!delivered(&session.store, &task).await);
}

/// A session that runs no background work opens no turn on an outcome, carries none in a person's
/// turn, and hands none back at a release that asks for them.
#[tokio::test(start_paused = true)]
async fn a_session_without_background_work_never_claims_an_outcome() {
    let given_back = Arc::new(Notify::new());
    let session = Setup::new(vec![text_round("hello")])
        .slots(Arc::new(GivenBack(Arc::clone(&given_back))))
        .open()
        .await;
    let row = session.row.expect("the row");
    let task = finished_outcome(&session.store, row).await;
    session.handle.wake();
    let status = within(session.handle.status()).await.expect("status");
    assert_eq!(status.state, SessionState::Idle);
    assert!(
        given_back.notified().now_or_never().is_none(),
        "no turn was admitted on the outcome"
    );
    let mut events = watch(&session.handle).await;
    within(session.handle.start(says("and?")))
        .await
        .expect("admitted");
    until_ended(&mut events).await;
    let request = session.provider.streams().first().expect("asked").clone();
    assert!(
        !request
            .messages
            .iter()
            .flat_map(|message| &message.content)
            .any(|block| matches!(block, ContentBlock::BackgroundReport { .. })),
        "no outcome rides with the prompt"
    );
    let released = within(session.handle.release(Undelivered::HandBack))
        .await
        .expect("released");
    assert!(released.outcomes.is_empty(), "none handed back");
    assert!(!delivered(&session.store, &task).await);
}

/// A release that asks for the outcomes is heard when one that did not came first: every release
/// is answered with them.
#[tokio::test(start_paused = true)]
async fn a_later_release_that_asks_for_the_outcomes_is_heard() {
    let gate = CancellationToken::new();
    let closing = Trap::at(Spot::RowsClose, Act::Hold);
    let session = Setup::new(vec![held(&gate)])
        .with_background()
        .trapped(Arc::clone(&closing))
        .open()
        .await;
    let row = session.row.expect("the row");
    within(session.handle.start(says("go")))
        .await
        .expect("admitted");
    requests_reach(&session.provider, 1).await;
    let task = finished_outcome(&session.store, row).await;
    let first = session.handle.release(Undelivered::Stay);
    // The stopped turn is held at its end, so the session is closing and still serving.
    within(closing.reached.notified()).await;
    let second = session.handle.release(Undelivered::HandBack);
    // Served after the second release, which it follows in the mailbox.
    let tools = within(session.handle.tools()).await;
    assert!(matches!(tools, Err(MekaError::SessionClosed)), "{tools:?}");
    closing.open.notify_one();
    for released in [within(first).await, within(second).await] {
        let released = released.expect("released");
        assert_eq!(
            released
                .outcomes
                .iter()
                .map(|outcome| outcome.id.as_str())
                .collect::<Vec<_>>(),
            [task.as_str()]
        );
    }
}

/// A turn a wake opened is not held: with nobody attached it runs past the grace.
#[tokio::test(start_paused = true)]
async fn a_wake_turn_with_nobody_attached_runs_past_the_grace() {
    let (session, reached, stopped) = waiting_in_a_tool().await;
    let row = session.row.expect("the row");
    left_for(
        &session.store,
        row,
        meka_base::conversation::InboxClass::Followup,
    )
    .await;
    session.handle.wake();
    within(reached.notified()).await;
    assert!(
        tokio::time::timeout(GRACE * 2, stopped.notified())
            .await
            .is_err(),
        "nothing stopped it"
    );
    let (mut events, _) = attach(&session.handle, Observer::default()).await;
    assert!(
        matches!(session.handle.live().state, SessionState::Busy(_)),
        "{:?}",
        session.handle.live().state
    );
    within(session.handle.stop(None)).await.expect("stopped");
    let (_, ended) = until_ended(&mut events).await;
    assert_eq!(ended.ending.reason, Some(CancelReason::Client));
}

/// A turn that failed settles only the items it was opened on: one that arrived while it ran
/// opens the next turn.
#[tokio::test(start_paused = true)]
async fn a_failed_turn_settles_only_the_items_it_was_opened_on() {
    let gate = CancellationToken::new();
    let session = Setup::new(vec![
        vec![MockEvent::Hold { gate: gate.clone() }, MockEvent::Fail {
            message: "no".to_string(),
        }],
        text_round("read it"),
    ])
    .open()
    .await;
    let row = session.row.expect("the row");
    let first = left_for(
        &session.store,
        row,
        meka_base::conversation::InboxClass::Followup,
    )
    .await;
    let mut events = watch(&session.handle).await;
    session.handle.wake();
    requests_reach(&session.provider, 1).await;
    let second = left_for(
        &session.store,
        row,
        meka_base::conversation::InboxClass::Followup,
    )
    .await;
    gate.cancel();
    let (_, ended) = until_ended(&mut events).await;
    assert_eq!(ended.ending.status, TurnStatus::Failed);
    let given_up = item(&session.store, first).await;
    assert_eq!(given_up.state(), InboxState::Withdrawn);
    assert!(
        given_up.failure.as_deref().is_some_and(|reason| reason
            .starts_with("the turn opened on it failed, and waiting would not change that")),
        "{given_up:?}"
    );
    let (seen, ended) = until_ended(&mut events).await;
    let Some(Event::Turn(TurnEvent::Started(opening))) = seen.first().map(|event| &**event) else {
        panic!("a turn started: {seen:?}");
    };
    assert_eq!(opening.opened_on, OpenedOn::Inbox {
        items: vec![second]
    });
    assert_eq!(ended.ending.status, TurnStatus::Succeeded);
    assert_eq!(
        item(&session.store, second).await.state(),
        InboxState::Delivered
    );
}

/// A turn on items the upstream failed once it was admitted, where waiting can help, puts them
/// off by the backoff and opens nothing again at once; when the upstream says it is back sooner
/// than the backoff, the wait is its word.
#[tokio::test(start_paused = true)]
async fn the_items_of_an_admitted_turn_the_upstream_failed_are_put_off() {
    let exhausted = |resets_after_secs| {
        vec![MockEvent::FailExhausted {
            message: "402".to_string(),
            resets_after_secs,
        }]
    };
    let session = Setup::new(vec![exhausted(None), exhausted(Some(15))])
        .open()
        .await;
    let row = session.row.expect("the row");
    let id = left_for(
        &session.store,
        row,
        meka_base::conversation::InboxClass::Followup,
    )
    .await;
    let mut events = watch(&session.handle).await;
    session.handle.wake();
    let (seen, ended) = until_ended(&mut events).await;
    assert!(seen.iter().any(|event| is_started(event)), "admitted");
    assert_eq!(ended.ending.status, TurnStatus::Failed);
    let status = within(session.handle.status()).await.expect("status");
    assert_eq!(
        status.state,
        SessionState::Idle,
        "nothing opens again at once"
    );
    assert_eq!(session.provider.streams().len(), 1, "one request was sent");
    let waits = item(&session.store, id).await;
    assert_eq!((waits.state(), waits.attempts), (InboxState::Pending, 1));
    let put_off = |waits: &InboxItem| {
        waits
            .not_before
            .map(|at| (at - waits.created_at).num_seconds())
    };
    assert_eq!(put_off(&waits), Some(10), "the backoff");
    tokio::time::advance(Duration::from_secs(10)).await;
    session.handle.wake();
    let (_, ended) = until_ended(&mut events).await;
    assert_eq!(ended.ending.status, TurnStatus::Failed);
    let waits = item(&session.store, id).await;
    assert_eq!(waits.attempts, 2);
    assert_eq!(
        put_off(&waits),
        Some(25),
        "fifteen seconds, the upstream's word, sooner than the twenty of the backoff"
    );
}

/// The items of a turn a wake opened whose task died are given up on, with the death as why:
/// waiting would not change it.
#[tokio::test(start_paused = true)]
async fn the_items_of_a_wake_turn_whose_task_died_are_given_up() {
    let gate = CancellationToken::new();
    let session = Setup::new(vec![holding(&gate)]).open().await;
    let row = session.row.expect("the row");
    let id = left_for(
        &session.store,
        row,
        meka_base::conversation::InboxClass::Followup,
    )
    .await;
    let mut events = watch(&session.handle).await;
    session.handle.wake();
    requests_reach(&session.provider, 1).await;
    session.handle.abort_turn_for_test();
    let (seen, ended) = until_ended(&mut events).await;
    assert_eq!(ended.ending.status, TurnStatus::Failed);
    let given_up = item(&session.store, id).await;
    assert_eq!(given_up.state(), InboxState::Withdrawn);
    assert_eq!(
        given_up.failure,
        Some(format!(
            "the turn opened on it failed, and waiting would not change that: {}",
            task_died().sentence()
        )),
        "the death is why"
    );
    assert!(inbox_changes(&seen).contains(&(id, Some(InboxState::Pending), InboxState::Withdrawn)));
    let status = within(session.handle.status()).await.expect("status");
    assert_eq!(status.state, SessionState::Idle);
    assert_eq!(session.provider.streams().len(), 1);
}

/// When an item and an outcome both wait, one turn opens, on the item, and carries the outcome.
#[tokio::test(start_paused = true)]
async fn an_item_and_an_outcome_that_both_wait_open_one_turn_on_the_item() {
    let session = Setup::new(vec![text_round("both read")])
        .with_background()
        .open()
        .await;
    let row = session.row.expect("the row");
    let id = left_for(
        &session.store,
        row,
        meka_base::conversation::InboxClass::Followup,
    )
    .await;
    let task = finished_outcome(&session.store, row).await;
    let mut events = watch(&session.handle).await;
    session.handle.wake();
    let (seen, ended) = until_ended(&mut events).await;
    let opening = started_after_its_claim(&seen);
    assert_eq!(
        (opening.source, &opening.opened_on),
        (TurnSource::Inbox, &OpenedOn::Inbox { items: vec![id] })
    );
    assert_eq!(ended.ending.status, TurnStatus::Succeeded);
    let request = session.provider.streams().first().expect("asked").clone();
    assert!(
        request
            .messages
            .iter()
            .flat_map(|message| &message.content)
            .any(|block| matches!(block,
                ContentBlock::BackgroundReport { task_ids, .. } if task_ids.contains(&task))),
        "the report rides with the item"
    );
    assert!(delivered(&session.store, &task).await);
    assert_eq!(
        item(&session.store, id).await.state(),
        InboxState::Delivered
    );
    let status = within(session.handle.status()).await.expect("status");
    assert_eq!(status.state, SessionState::Idle, "no second turn");
    assert_eq!(session.provider.streams().len(), 1);
}

/// The project a session's row is moved onto is what its next turn runs under: admission applies
/// it to the engine.
#[tokio::test(start_paused = true)]
async fn the_project_a_row_is_moved_onto_is_applied_at_the_next_admission() {
    let session = Setup::new(vec![text_round("filed")]).open().await;
    let row = session.row.expect("the row");
    session
        .store
        .add_project("rendering")
        .await
        .expect("a project");
    session
        .store
        .update_session(row, SessionPatch {
            project: Some("rendering".to_string()),
            ..SessionPatch::default()
        })
        .await
        .expect("moved");
    assert_eq!(session.agent.project(), None);
    within(session.handle.start(says("go")))
        .await
        .expect("admitted");
    assert_eq!(session.agent.project().as_deref(), Some("rendering"));
}

// A server's tools changing.

/// Have the client list `eager` and `deferred` for `server`, named in full, as a server does once
/// it connects or says its tools changed: every observer of the client is told.
pub(crate) async fn publish<S: AsRef<str>>(
    manager: &meka_mcp::McpClientManager,
    server: &str,
    eager: &[S],
    deferred: &[S],
) {
    let entry = manager.server_entry(server).expect("a configured server");
    let tool = |name: &S| {
        Arc::new(meka_mcp::McpTool::for_test(
            name.as_ref().to_string(),
            name.as_ref().to_string(),
            "listed".to_string(),
            serde_json::json!({"type": "object", "properties": {}}),
            Permission::Read,
            Arc::clone(&entry),
        ))
    };
    manager
        .update_server_tools_for_test(&entry, meka_mcp::ServerTools {
            tools: eager.iter().chain(deferred).map(tool).collect(),
            deferred: deferred
                .iter()
                .map(|name| name.as_ref().to_string())
                .collect(),
        })
        .await;
}

/// The names of the tools the session's registry holds now, asked of the session: answered once
/// every command sent before it, the session's word of a listing staged included, has been served.
async fn registered(session: &Opened) -> Vec<String> {
    within(session.handle.tools())
        .await
        .expect("the tools")
        .into_iter()
        .map(|tool| tool.name)
        .collect()
}

/// The names of the tools the provider's `request`-th request carried, in its order.
fn carried(session: &Opened, request: usize) -> Vec<String> {
    session.provider.streams()[request]
        .tools
        .iter()
        .map(|tool| tool.name.clone())
        .collect()
}

fn names(names: &[&str]) -> Vec<String> {
    names.iter().map(|name| name.to_string()).collect()
}

/// A listing served while the session is idle is its registry's at once, and its next turn's first
/// request carries it.
#[tokio::test(start_paused = true)]
async fn an_idle_sessions_listing_is_its_registrys_at_once_and_in_its_next_turns_first_request() {
    let session = Setup::new(vec![text_round("ok")])
        .following(&["srv"])
        .open()
        .await;
    let manager = session.mcp.clone().expect("the client");
    // Served once the session follows the client, which it does before it serves anything.
    within(session.handle.status()).await.expect("status");
    publish(&manager, "srv", &["mcp__srv__a"], &[]).await;
    assert!(
        registered(&session)
            .await
            .contains(&"mcp__srv__a".to_string())
    );
    let mut events = watch(&session.handle).await;
    within(session.handle.start(says("go")))
        .await
        .expect("admitted");
    until_ended(&mut events).await;
    assert!(carried(&session, 0).contains(&"mcp__srv__a".to_string()));
}

/// A listing the client tells while the session serves nothing, stuck as in a call, is staged all
/// the same, where it arrives, and the registry's once it is taken.
#[tokio::test(start_paused = true)]
async fn a_listing_told_while_the_session_serves_nothing_is_staged_all_the_same() {
    let session = Setup::new(Vec::new()).following(&["srv"]).open().await;
    let manager = session.mcp.clone().expect("the client");
    within(session.handle.status()).await.expect("status");
    let go_on = session.handle.stall_for_test();
    publish(&manager, "srv", &["mcp__srv__a"], &[]).await;
    let registry = session.agent.tool_registry();
    assert!(registry.get("mcp__srv__a").is_none(), "staged, not written");
    registry.take_staged();
    assert!(
        registry.get("mcp__srv__a").is_some(),
        "staged while the session served nothing"
    );
    drop(go_on);
}

/// A listing that arrives while a round's request is in flight waits for the next round's top:
/// the registry keeps the round's list while the turn runs, the round's calls reach the tools it
/// listed, and the next request carries the change.
#[tokio::test(start_paused = true)]
async fn a_listing_during_a_rounds_request_reaches_the_next_request_and_not_the_rounds_calls() {
    let gate = CancellationToken::new();
    let mut round = holding(&gate);
    round.extend(tool_round(vec![call(
        "call-a",
        "mcp__srv__a",
        serde_json::json!({}),
    )]));
    let session = Setup::new(vec![round, text_round("done")])
        .following(&["srv"])
        .open()
        .await;
    let manager = session.mcp.clone().expect("the client");
    publish(&manager, "srv", &["mcp__srv__a"], &[]).await;
    let mut events = watch(&session.handle).await;
    within(session.handle.start(says("go")))
        .await
        .expect("admitted");
    requests_reach(&session.provider, 1).await;
    publish(&manager, "srv", &["mcp__srv__b"], &[]).await;
    let held = registered(&session).await;
    assert!(
        held.contains(&"mcp__srv__a".to_string()) && !held.contains(&"mcp__srv__b".to_string()),
        "the registry keeps the round's list while the turn runs: {held:?}"
    );
    gate.cancel();
    until_ended(&mut events).await;
    assert_eq!(
        carried(&session, 0)
            .iter()
            .filter(|name| name.starts_with("mcp__srv__"))
            .collect::<Vec<_>>(),
        ["mcp__srv__a"]
    );
    assert_eq!(
        carried(&session, 1)
            .iter()
            .filter(|name| name.starts_with("mcp__srv__"))
            .collect::<Vec<_>>(),
        ["mcp__srv__b"]
    );
    assert!(
        session.provider.streams()[1]
            .tools_used
            .iter()
            .any(|used| used.name == "mcp__srv__a"),
        "the round's call reached the tool the round listed"
    );
}

/// A listing that arrives between two rounds, as the first round's results are saved, is the next
/// round's request's.
#[tokio::test(start_paused = true)]
async fn a_listing_between_two_rounds_is_in_the_next_rounds_request() {
    let trap = Trap::at(Spot::RoundsSave, Act::Hold);
    let session = Setup::new(vec![
        tool_round(vec![echo("call-1", "hi")]),
        text_round("done"),
    ])
    .tools(vec![Arc::new(Echo)])
    .following(&["srv"])
    .trapped(Arc::clone(&trap))
    .open()
    .await;
    let manager = session.mcp.clone().expect("the client");
    let mut events = watch(&session.handle).await;
    within(session.handle.start(says("go")))
        .await
        .expect("admitted");
    within(trap.reached.notified()).await;
    publish(&manager, "srv", &["mcp__srv__b"], &[]).await;
    assert!(
        !registered(&session)
            .await
            .contains(&"mcp__srv__b".to_string())
    );
    trap.open.notify_one();
    until_ended(&mut events).await;
    assert!(!carried(&session, 0).contains(&"mcp__srv__b".to_string()));
    assert!(carried(&session, 1).contains(&"mcp__srv__b".to_string()));
}

/// Listings that arrive while a turn runs end, at the next round's top, on each server's latest:
/// a server listed twice keeps its later list alone, and the other server's is not lost.
#[tokio::test(start_paused = true)]
async fn a_server_listed_twice_during_a_turn_ends_on_its_later_listing() {
    let gate = CancellationToken::new();
    let mut round = holding(&gate);
    round.extend(tool_round(vec![echo("call-1", "hi")]));
    let session = Setup::new(vec![round, text_round("done")])
        .tools(vec![Arc::new(Echo)])
        .following(&["srv", "other"])
        .open()
        .await;
    let manager = session.mcp.clone().expect("the client");
    let mut events = watch(&session.handle).await;
    within(session.handle.start(says("go")))
        .await
        .expect("admitted");
    requests_reach(&session.provider, 1).await;
    publish(&manager, "srv", &["mcp__srv__first"], &[]).await;
    publish(&manager, "other", &["mcp__other__x"], &[]).await;
    publish(&manager, "srv", &["mcp__srv__second"], &[]).await;
    registered(&session).await;
    gate.cancel();
    until_ended(&mut events).await;
    let servers: Vec<String> = carried(&session, 1)
        .into_iter()
        .filter(|name| name.starts_with("mcp__srv__") || name.starts_with("mcp__other__"))
        .collect();
    assert_eq!(servers, names(&["mcp__other__x", "mcp__srv__second"]));
}

/// A listing that arrives after a turn's last round has begun is the registry's once the session
/// is idle again, ahead of the turn's end, without a round to take it.
#[tokio::test(start_paused = true)]
async fn a_listing_after_the_last_rounds_top_is_applied_when_the_turn_ends() {
    let trap = Trap::at(Spot::RowsClose, Act::Hold);
    let session = Setup::new(vec![text_round("done")])
        .following(&["srv"])
        .trapped(Arc::clone(&trap))
        .open()
        .await;
    let manager = session.mcp.clone().expect("the client");
    let mut events = watch(&session.handle).await;
    within(session.handle.start(says("go")))
        .await
        .expect("admitted");
    within(trap.reached.notified()).await;
    publish(&manager, "srv", &["mcp__srv__b"], &[]).await;
    assert!(
        !registered(&session)
            .await
            .contains(&"mcp__srv__b".to_string())
    );
    trap.open.notify_one();
    until_ended(&mut events).await;
    assert!(
        session.agent.tool_registry().get("mcp__srv__b").is_some(),
        "taken as the session became idle, ahead of the turn's end"
    );
}

/// The listings the client hands over as the session starts following it, the registry's as it was
/// built, change no request: a session whose history loaded a deferred tool sends a first request
/// whose tools are the built registry's, the loaded one included, in the same order.
#[tokio::test(start_paused = true)]
async fn the_replay_at_a_sessions_opening_changes_no_request() {
    let load = Message {
        role: Role::Assistant,
        content: vec![ContentBlock::ToolUse {
            id: "load-1".to_string(),
            name: "tool_load".to_string(),
            input: serde_json::json!({"name": "mcp__srv__d"}),
            unparsed: None,
            provider_fields: None,
        }],
        provider_fields: None,
    };
    let loaded = Message {
        role: Role::User,
        content: vec![ContentBlock::ToolResult {
            tool_use_id: "load-1".to_string(),
            content: vec![meka_base::conversation::ToolResultContent::Text {
                text: "loaded".to_string(),
            }],
            is_error: false,
            display: None,
        }],
        provider_fields: None,
    };
    let session = Setup::new(vec![text_round("ok")])
        .seeded(vec![Message::user("load it"), load, loaded])
        .following(&["srv"])
        .listed("srv", &["mcp__srv__e"], &["mcp__srv__d"])
        .open()
        .await;
    let built: Vec<String> = session
        .agent
        .tool_registry()
        .active_tools(&names(&["mcp__srv__d"]))
        .definitions
        .into_iter()
        .map(|tool| tool.name)
        .collect();
    assert_eq!(
        built.last().map(String::as_str),
        Some("mcp__srv__d"),
        "{built:?}"
    );
    // Served once the session follows the client, behind the word of the replay it stages as it
    // starts to, and the turn behind it.
    within(session.handle.status()).await.expect("status");
    let mut events = watch(&session.handle).await;
    within(session.handle.start(says("go")))
        .await
        .expect("admitted");
    until_ended(&mut events).await;
    assert_eq!(carried(&session, 0), built);
}

/// What the client sends is no activity: a session idle past its time is let go although listings
/// kept arriving, and once it has closed the client tells it nothing more.
#[tokio::test(start_paused = true)]
async fn a_session_idle_past_its_time_is_let_go_although_listings_kept_arriving() {
    let idle = Duration::from_secs(60);
    let session = Setup::new(Vec::new())
        .following(&["srv"])
        .idle_after(idle)
        .open()
        .await;
    let manager = session.mcp.clone().expect("the client");
    let mut events = watch(&session.handle).await;
    let watched_at = tokio::time::Instant::now();
    for step in ["mcp__srv__a", "mcp__srv__b"] {
        tokio::time::advance(idle / 3).await;
        publish(&manager, "srv", &[step], &[]).await;
    }
    loop {
        if matches!(*next(&mut events).await.event, Event::Closed) {
            break;
        }
    }
    assert!(
        watched_at.elapsed() <= idle,
        "let go its idle time after its last activity, not after the last listing: {:?}",
        watched_at.elapsed()
    );
    assert_eq!(
        manager.observers_for_test().await,
        0,
        "nothing follows the client for it now"
    );
}

// An edit in flight, and a compaction between turns.

/// One round's reply, saying `words`.
fn replies(words: &[&str]) -> Vec<Vec<MockEvent>> {
    words.iter().map(|words| text_round(words)).collect()
}

/// Run a turn saying `words` on `session`, and wait for its end.
async fn a_turn(session: &Opened, events: &mut Subscription, words: &str) -> TurnClosing {
    within(session.handle.start(says(words)))
        .await
        .expect("admitted");
    until_ended(events).await.1
}

/// Whether the `request`-th request carried a message holding `words`.
fn carried_words(session: &Opened, request: usize, words: &str) -> bool {
    session.provider.streams()[request]
        .messages
        .iter()
        .flat_map(|message| &message.content)
        .any(|block| matches!(block, ContentBlock::Text { text, .. } if text.contains(words)))
}

fn one_turn() -> RewindTo {
    RewindTo::Turns(std::num::NonZeroUsize::MIN)
}

/// An edit in flight shows the session busy with an edit and never with a turn: a start, a
/// compaction and a setting that waits for idle are refused as an edit in flight, in words that
/// name no cancel, a stop finds no turn, and a setting that does not wait is made; once the edit
/// has ended the session is idle.
#[tokio::test(start_paused = true)]
async fn an_edit_in_flight_is_shown_busy_with_an_edit_and_never_as_a_turn() {
    let session = Setup::new(replies(&["one"])).open().await;
    let mut events = watch(&session.handle).await;
    a_turn(&session, &mut events, "hello").await;
    let (there, go_on) = session.handle.hold_the_next_flight_for_test();
    let exported = session.handle.export();
    within(there).await.expect("the export's task holds");

    let live = session.handle.live();
    assert_eq!(
        (live.state, live.turn),
        (SessionState::Busy(Work::Edit), None)
    );
    let in_flight = |refused: Result<()>| {
        assert!(
            matches!(&refused, Err(MekaError::EditInFlight { .. })),
            "{refused:?}"
        );
        assert!(
            refused.is_err_and(|refused| !refused.to_string().contains("cancel")),
            "no cancel is a remedy for an edit"
        );
    };
    in_flight(within(session.handle.start(says("again"))).await.map(drop));
    in_flight(
        within(session.handle.compact(Compact {
            instructions: None,
            keep_recent: None,
            unless_changed: None,
        }))
        .await
        .map(drop),
    );
    let stopped = within(session.handle.stop(None)).await.expect("answered");
    assert_eq!(stopped.turn, None);
    within(session.handle.set(SettingChange::Approvals(true)))
        .await
        .expect("made while the edit runs");
    in_flight(
        within(
            session
                .handle
                .set(SettingChange::Profile("other-profile".to_string())),
        )
        .await
        .map(drop),
    );
    drop(go_on);
    within(exported).await.expect("exported");
    assert_eq!(session.handle.live().state, SessionState::Idle);
}

/// A release during an edit lets the edit run to its end and answers it before the session
/// closes.
#[tokio::test(start_paused = true)]
async fn a_release_during_an_edit_answers_the_edit_before_the_session_closes() {
    let session = Setup::new(replies(&["one", "two"])).open().await;
    let mut events = watch(&session.handle).await;
    a_turn(&session, &mut events, "first").await;
    a_turn(&session, &mut events, "second").await;
    let (there, go_on) = session.handle.hold_the_next_flight_for_test();
    let rewinding = session.handle.rewind(one_turn(), None);
    within(there).await.expect("the rewind's task holds");

    let released = session.handle.release(Undelivered::Stay);
    drop(go_on);
    within(released).await.expect("released");
    let rewound = rewinding
        .now_or_never()
        .expect("answered before the session closed");
    assert!(rewound.is_ok(), "{rewound:?}");
}

/// An item left for the session while an edit runs opens its turn as the edit ends.
#[tokio::test(start_paused = true)]
async fn an_item_left_during_an_edit_opens_its_turn_as_the_edit_ends() {
    let session = Setup::new(replies(&["read"])).open().await;
    let mut events = watch(&session.handle).await;
    let (there, go_on) = session.handle.hold_the_next_flight_for_test();
    let exported = session.handle.export();
    within(there).await.expect("the export's task holds");
    let left = within(session.handle.enqueue(followup("look at this")))
        .await
        .expect("left");
    assert!(session.provider.streams().is_empty(), "nothing opens yet");

    drop(go_on);
    within(exported).await.expect("exported");
    let (seen, ended) = until_ended(&mut events).await;
    let opened = seen.iter().find_map(|event| match &**event {
        Event::Turn(TurnEvent::Started(opening)) => Some(opening.opened_on.clone()),
        _ => None,
    });
    assert_eq!(
        opened,
        Some(OpenedOn::Inbox {
            items: vec![left.item.id]
        })
    );
    assert_eq!(ended.ending.status, TurnStatus::Succeeded);
}

/// A listing staged while an edit runs is the registry's once the edit ends, and not before.
#[tokio::test(start_paused = true)]
async fn a_tool_listing_staged_during_an_edit_is_the_registry_s_at_its_end() {
    let session = Setup::new(Vec::new()).following(&["srv"]).open().await;
    let manager = session.mcp.clone().expect("the client");
    within(session.handle.status()).await.expect("status");
    let (there, go_on) = session.handle.hold_the_next_flight_for_test();
    let exported = session.handle.export();
    within(there).await.expect("the export's task holds");
    publish(&manager, "srv", &["mcp__srv__a"], &[]).await;
    assert!(
        !registered(&session)
            .await
            .contains(&"mcp__srv__a".to_string()),
        "staged while the edit runs"
    );

    drop(go_on);
    within(exported).await.expect("exported");
    assert!(
        session.agent.tool_registry().get("mcp__srv__a").is_some(),
        "the registry's as the edit ended"
    );
}

/// An edit whose task dies is answered as work that did not end, and the next turn runs on the
/// conversation read again from the rows, which hold what the edit made.
#[tokio::test(start_paused = true)]
async fn an_edit_whose_task_dies_is_answered_unsettled_and_the_next_turn_reads_the_rows() {
    let session = Setup::new(replies(&["one", "two", "three"])).open().await;
    let mut events = watch(&session.handle).await;
    a_turn(&session, &mut events, "first").await;
    a_turn(&session, &mut events, "second").await;
    let (there, go_on) = session.handle.hold_the_next_flight_for_test();
    let rewinding = session.handle.rewind(one_turn(), None);
    within(there).await.expect("held once it has cut");

    session.handle.abort_turn_for_test();
    let refused = within(rewinding).await;
    assert_eq!(
        refused.map(|_| ()).map_err(|error| error.to_string()),
        Err(edit_died("rewind the conversation").to_string())
    );
    drop(go_on);
    a_turn(&session, &mut events, "third").await;
    assert!(carried_words(&session, 2, "first"));
    assert!(
        !carried_words(&session, 2, "second"),
        "the rows' rewind is in what the next turn sends"
    );
}

/// A rewind whose task dies once the store has taken its write, before its report, has its row
/// read back and published before it is answered, and the session's record, which the rewind moved,
/// behind it.
#[tokio::test(start_paused = true)]
async fn a_rewind_whose_task_dies_after_its_write_is_published_before_it_is_answered() {
    let session = Setup::new(replies(&["one", "two"]))
        .trapped(Trap::at(Spot::RewindsSave, Act::WriteThenDie))
        .open()
        .await;
    let mut events = watch(&session.handle).await;
    a_turn(&session, &mut events, "first").await;
    a_turn(&session, &mut events, "second").await;

    let refused = within(session.handle.rewind(one_turn(), None)).await;
    assert!(
        matches!(refused, Err(MekaError::Internal(_))),
        "{refused:?}"
    );
    let told: Vec<&'static str> = waiting(&mut events)
        .iter()
        .filter_map(|event| match &**event {
            Event::Recorded(Recorded {
                row: Row::Rewind { .. },
                ..
            }) => Some("rewind"),
            Event::Session(_) => Some("record"),
            _ => None,
        })
        .collect();
    assert_eq!(
        told,
        ["rewind", "record"],
        "the rewind the store took, then the row it moved"
    );
}

/// A rewind of a session resident here cuts what its next turn sends, and by the time it is
/// answered an observer holds its row, the history's change and the session's record, in that
/// order.
#[tokio::test(start_paused = true)]
async fn a_resident_rewind_cuts_what_the_next_turn_sends() {
    let session = Setup::new(replies(&["one", "two", "three"])).open().await;
    let mut events = watch(&session.handle).await;
    a_turn(&session, &mut events, "first").await;
    a_turn(&session, &mut events, "second").await;

    let rewound = within(session.handle.rewind(one_turn(), None))
        .await
        .expect("rewound");
    assert!(matches!(rewound.rewind.row, Row::Rewind { .. }));
    let held: Vec<&'static str> = waiting(&mut events)
        .iter()
        .filter_map(|event| match &**event {
            Event::Recorded(recorded) if recorded.position == rewound.position => Some("rewind"),
            Event::HistoryChanged {
                position,
                because: HistoryChange::Rewound,
            } if *position == rewound.position => Some("history"),
            Event::Session(_) => Some("record"),
            _ => None,
        })
        .collect();
    assert_eq!(held, ["rewind", "history", "record"]);
    a_turn(&session, &mut events, "third").await;
    assert!(carried_words(&session, 2, "first"));
    assert!(!carried_words(&session, 2, "second"));
}

/// Two turns behind it, one for a summary to come: a conversation to compact.
async fn compactable(setup: Setup) -> (Opened, Subscription) {
    let session = setup.open().await;
    let mut events = watch(&session.handle).await;
    a_turn(&session, &mut events, "first").await;
    (session, events)
}

/// A compaction at the turn cap is refused as too many turns: it takes a turn's slot.
#[tokio::test(start_paused = true)]
async fn a_compaction_at_the_turn_cap_is_refused_too_many_turns() {
    let session = Setup::new(replies(&["a summary"]))
        .seeded(vec![Message::user("hello"), Message::assistant_text("hi")])
        .slots(Capped::at(0))
        .open()
        .await;
    let refused = within(session.handle.compact(Compact::default())).await;
    assert!(
        matches!(refused, Err(MekaError::TooManyTurns { .. })),
        "{refused:?}"
    );
    assert!(session.provider.streams().is_empty());
}

/// A compaction refused before its row, with nothing to compact, is told to its caller and
/// nobody else.
#[tokio::test(start_paused = true)]
async fn a_compaction_with_nothing_to_compact_is_refused_and_announced_to_nobody() {
    let session = Setup::new(Vec::new()).open().await;
    let mut events = watch(&session.handle).await;
    let refused = within(session.handle.compact(Compact::default())).await;
    assert!(matches!(refused, Err(MekaError::Config(_))), "{refused:?}");
    let status = within(session.handle.status()).await.expect("status");
    assert_eq!(status.state, SessionState::Idle);
    assert!(
        !waiting(&mut events).iter().any(|event| of_a_turn(event)),
        "nobody is told of it"
    );
    assert_eq!(rows(&session).await, 0);
}

/// A compaction between turns is a turn: shown busy with a compaction and with its opening while
/// it runs, framed by both turn events, and answered with its boundary once it has ended.
#[tokio::test(start_paused = true)]
async fn a_compaction_between_turns_is_a_turn_with_both_events() {
    let (session, mut events) = compactable(Setup::new(replies(&["one", "a summary"]))).await;
    let (there, go_on) = session.handle.hold_the_next_flight_for_test();
    let compacting = session.handle.compact(Compact::default());
    within(there).await.expect("the compaction's task holds");

    let live = session.handle.live();
    assert_eq!(live.state, SessionState::Busy(Work::Compaction));
    assert_eq!(
        live.turn.map(|opening| opening.source),
        Some(TurnSource::Compaction)
    );
    drop(go_on);
    let (seen, ended) = until_ended(&mut events).await;
    let told: Vec<&'static str> = seen
        .iter()
        .filter_map(|event| match &**event {
            Event::Turn(TurnEvent::Started(_)) => Some("started"),
            Event::Compaction(CompactionEvent::Started { .. }) => Some("compaction"),
            Event::Recorded(Recorded {
                row: Row::Compaction { .. },
                ..
            }) => Some("boundary"),
            Event::HistoryChanged {
                because: HistoryChange::Compacted,
                ..
            } => Some("history"),
            Event::Turn(TurnEvent::Ended(_)) => Some("ended"),
            _ => None,
        })
        .collect();
    assert_eq!(told, [
        "started",
        "compaction",
        "boundary",
        "history",
        "ended"
    ]);
    assert_eq!(ended.ending.status, TurnStatus::Succeeded);
    let compacted = within(compacting).await.expect("compacted");
    assert!(matches!(compacted.compaction.row, Row::Compaction { .. }));
    let row = row_of(&session, ended.turn_id).await.expect("its row");
    assert_eq!(row.source, TurnSource::Compaction);
}

/// Each event a session publishes says the turn in flight as it was published: a turn's own start
/// and end that turn, everything between them that turn, and what is said between turns none. An
/// observer attaching after is replayed each with the turn it was published in, and each turn's
/// end says who opened it.
#[tokio::test(start_paused = true)]
async fn each_event_says_the_turn_it_was_published_in_and_the_ring_replays_it() {
    let (session, mut events) = compactable(Setup::new(replies(&["one", "a summary"]))).await;
    within(session.handle.set(SettingChange::Pinned(true)))
        .await
        .expect("pinned");
    within(session.handle.compact(Compact::default()))
        .await
        .expect("compacted");
    until_ended(&mut events).await;
    let mut replay = within(session.handle.attach(Observer {
        reads_from: ReadFrom::Held,
        ..Observer::default()
    }))
    .await
    .expect("attached");
    let mut said = Vec::new();
    while let Some(Some(published)) = replay.next().now_or_never() {
        said.push(published);
    }
    let mut in_flight = None;
    let mut between = 0;
    let mut sources = Vec::new();
    for published in said.iter().filter(|published| published.id.is_some()) {
        let expected = match &*published.event {
            Event::Turn(TurnEvent::Started(opening)) => {
                in_flight = Some(opening.turn_id);
                in_flight
            }
            Event::Turn(TurnEvent::Ended(closing)) => {
                sources.push(closing.source);
                in_flight.take()
            }
            _ => in_flight,
        };
        if expected.is_none() {
            between += 1;
        }
        assert_eq!(published.turn, expected, "{:?}", published.event);
    }
    assert!(between > 0, "something was said between turns: {said:?}");
    assert_eq!(sources, [TurnSource::Client, TurnSource::Compaction]);
    assert!(
        said.iter()
            .filter(|published| published.id.is_none())
            .all(|published| published.turn.is_none()),
        "what is said to one observer is said in no turn"
    );
}

/// A compaction whose task dies after its close ends on the ending its close recorded, which its
/// row keeps, and its caller is told it did not end.
#[tokio::test(start_paused = true)]
async fn a_compaction_whose_task_dies_after_its_close_keeps_the_ending_it_recorded() {
    let (session, mut events) = compactable(Setup::new(replies(&["one", "a summary"]))).await;
    let (there, _go_on) = session.handle.hold_the_next_flight_for_test();
    let compacting = session.handle.compact(Compact::default());
    within(there).await.expect("held once it has closed");

    session.handle.abort_turn_for_test();
    let (_, ended) = until_ended(&mut events).await;
    assert_eq!(ended.ending.status, TurnStatus::Succeeded);
    let row = row_of(&session, ended.turn_id).await.expect("its row");
    assert_eq!(row.status, Some(TurnStatus::Succeeded));
    let refused = within(compacting).await;
    assert!(
        matches!(&refused, Err(MekaError::Internal(said)) if said == TASK_DIED),
        "{refused:?}"
    );
}

/// A listing staged while a compaction runs is the registry's once it has ended, and not before.
#[tokio::test(start_paused = true)]
async fn a_tool_listing_staged_during_a_compaction_is_taken_as_it_ends_and_not_before() {
    let (session, mut events) =
        compactable(Setup::new(replies(&["one", "a summary"])).following(&["srv"])).await;
    let manager = session.mcp.clone().expect("the client");
    let (there, go_on) = session.handle.hold_the_next_flight_for_test();
    let compacting = session.handle.compact(Compact::default());
    within(there).await.expect("the compaction's task holds");
    publish(&manager, "srv", &["mcp__srv__a"], &[]).await;
    assert!(
        !registered(&session)
            .await
            .contains(&"mcp__srv__a".to_string()),
        "staged while the compaction runs"
    );

    drop(go_on);
    until_ended(&mut events).await;
    within(compacting).await.expect("compacted");
    assert!(session.agent.tool_registry().get("mcp__srv__a").is_some());
}

/// A rewind is activity for the idle clock and an export, a read of the rows, is not: a session
/// rewound and then exported is let go its idle time after the rewind.
#[tokio::test(start_paused = true)]
async fn a_rewind_is_activity_for_the_idle_clock_and_an_export_is_not() {
    let idle = Duration::from_secs(60);
    let session = Setup::new(replies(&["one", "two"]))
        .idle_after(idle)
        .open()
        .await;
    let mut events = watch(&session.handle).await;
    a_turn(&session, &mut events, "first").await;
    a_turn(&session, &mut events, "second").await;
    tokio::time::advance(idle / 2).await;
    let rewound_at = tokio::time::Instant::now();
    within(session.handle.rewind(one_turn(), None))
        .await
        .expect("rewound");
    // Past an idle time from the turns' end, short of one from the rewind.
    tokio::time::advance(idle * 3 / 4).await;
    within(session.handle.export())
        .await
        .map(drop)
        .expect("exported");
    loop {
        if matches!(*next(&mut events).await.event, Event::Closed) {
            break;
        }
    }
    assert_eq!(rewound_at.elapsed(), idle);
}

/// An export of a session whose turn is in flight is refused as such: it is made while the
/// session stands still.
#[tokio::test(start_paused = true)]
async fn an_export_while_a_turn_runs_is_refused_as_in_flight() {
    let gate = CancellationToken::new();
    let session = Setup::new(vec![holding(&gate)]).open().await;
    let mut events = watch(&session.handle).await;
    within(session.handle.start(says("hold")))
        .await
        .expect("admitted");
    let refused = within(session.handle.export()).await.map(drop);
    assert!(
        matches!(refused, Err(MekaError::TurnInFlight { doing }) if doing == "export the session"),
        "{refused:?}"
    );
    gate.cancel();
    until_ended(&mut events).await;
}

/// A compaction unless the conversation has changed is refused once it has moved past the
/// position named, with where it is now, and nothing of it is told: no turn, no compaction, no
/// row, no request.
#[tokio::test(start_paused = true)]
async fn a_compaction_unless_changed_is_refused_once_the_conversation_has_moved() {
    let session = Setup::new(replies(&["one", "two", "a summary"]))
        .open()
        .await;
    let row = session.row.expect("the row");
    let mut events = watch(&session.handle).await;
    a_turn(&session, &mut events, "first").await;
    let position = async || {
        session
            .store
            .last_log_row(row)
            .await
            .expect("the log")
            .expect("a row")
    };
    let read = position().await;
    a_turn(&session, &mut events, "second").await;
    let now = position().await;
    let turns = rows(&session).await;

    let refused = within(session.handle.compact(Compact {
        unless_changed: Some(RowPosition(read)),
        ..Compact::default()
    }))
    .await
    .map(drop);
    assert!(
        matches!(refused, Err(MekaError::Precondition { position }) if position == now),
        "{refused:?}"
    );
    assert!(waiting(&mut events).is_empty(), "nobody is told of it");
    assert_eq!(rows(&session).await, turns, "no row");
    assert!(
        session.provider.completions().is_empty(),
        "no summary asked for"
    );
}

/// A compaction between turns stopped while it waits to ask its provider again ends as a stopped
/// turn does: its row and its end say why the stop came, its caller is told it was stopped, and
/// the conversation is as it was.
#[tokio::test(start_paused = true)]
async fn a_compaction_stopped_while_it_waits_to_ask_again_ends_as_a_stopped_turn() {
    let overloaded = vec![MockEvent::FailRetryable {
        message: "overloaded".to_string(),
        retry_after_secs: Some(5),
    }];
    let (session, mut events) = compactable(Setup::new(vec![
        text_round("one"),
        overloaded,
        text_round("a summary"),
    ]))
    .await;
    let row = session.row.expect("the row");
    let before = session
        .store
        .load_conversation(row)
        .await
        .expect("the conversation")
        .conversation;

    let compacting = session.handle.compact(Compact::default());
    loop {
        if is_started(&next(&mut events).await.event) {
            break;
        }
    }
    within(session.handle.stop_for(None, CancelReason::ServerShutdown))
        .await
        .expect("stopped");
    let (_, ended) = until_ended(&mut events).await;
    assert_eq!(
        (ended.ending.status, ended.ending.reason),
        (TurnStatus::Canceled, Some(CancelReason::ServerShutdown))
    );
    let row_of_it = row_of(&session, ended.turn_id).await.expect("its row");
    assert_eq!(
        (row_of_it.status, row_of_it.reason),
        (
            Some(TurnStatus::Canceled),
            Some(CancelReason::ServerShutdown)
        )
    );
    let refused = within(compacting).await.map(drop);
    assert!(
        matches!(refused, Err(MekaError::Interrupted)),
        "{refused:?}"
    );
    let after = session
        .store
        .load_conversation(row)
        .await
        .expect("the conversation")
        .conversation;
    assert_eq!(after.as_slice(), before.as_slice(), "as it was");
    assert_eq!(
        session.store.count_compactions(row).await.expect("counted"),
        0
    );
}

/// A compaction between turns stopped before its summary comes back is not cut: a caller asks for
/// it as a person does, so it runs to its end and is answered with its boundary.
#[tokio::test(start_paused = true)]
async fn a_compaction_stopped_before_its_summary_comes_back_is_made_all_the_same() {
    let gate = CancellationToken::new();
    let mut summary = holding(&gate);
    summary.extend(text_round("a summary"));
    let (session, mut events) = compactable(Setup::new(vec![text_round("one"), summary])).await;

    let compacting = session.handle.compact(Compact::default());
    loop {
        if is_started(&next(&mut events).await.event) {
            break;
        }
    }
    within(session.handle.stop(None)).await.expect("stopped");
    gate.cancel();
    let (_, ended) = until_ended(&mut events).await;
    assert_eq!(ended.ending.status, TurnStatus::Succeeded);
    let compacted = within(compacting).await.expect("compacted");
    assert!(matches!(compacted.compaction.row, Row::Compaction { .. }));
}

/// A session whose row is not written yet has nothing to edit or compact: each is refused as not
/// stored, and nothing is told. The compaction asks for no slot first: none is free here.
#[tokio::test(start_paused = true)]
async fn an_edit_or_a_compaction_of_a_session_with_no_row_is_refused_as_not_stored() {
    let session = Setup::new(Vec::new())
        .unwritten()
        .slots(Capped::at(0))
        .open()
        .await;
    let mut events = watch(&session.handle).await;

    let refusals = [
        (
            "compact",
            within(session.handle.compact(Compact::default()))
                .await
                .map(drop),
        ),
        (
            "rewind",
            within(session.handle.rewind(one_turn(), None))
                .await
                .map(drop),
        ),
        (
            "fork",
            within(session.handle.fork(Fork::default())).await.map(drop),
        ),
        ("export", within(session.handle.export()).await.map(drop)),
    ];
    for (command, refused) in refusals {
        assert!(
            matches!(refused, Err(MekaError::SessionNotStored)),
            "{command}: {refused:?}"
        );
    }
    assert!(waiting(&mut events).is_empty(), "nothing is told");
    assert_eq!(session.handle.live().state, SessionState::Idle);
}

/// A delete of a session whose row is not written yet is refused as not stored, and lets nothing
/// go: the session goes on serving, and nothing is told.
#[tokio::test(start_paused = true)]
async fn a_delete_of_a_session_with_no_row_is_refused_and_lets_nothing_go() {
    let session = Setup::new(Vec::new()).unwritten().open().await;
    let mut events = watch(&session.handle).await;

    let refused = within(session.handle.delete()).await;
    assert!(
        matches!(refused, Err(MekaError::SessionNotStored)),
        "{refused:?}"
    );
    within(session.handle.status())
        .await
        .expect("it goes on serving");
    assert!(waiting(&mut events).is_empty(), "nothing is told");
}

/// A sub-agent of `session`'s, written, and its lock held as another holder holds it: an edit of
/// it under way, here or in another process.
async fn a_sub_agent_held_elsewhere(session: &Opened) -> (Uuid, meka_base::fs::FileLock) {
    let (child, lock) = session
        .store
        .create_child_session_for_test(
            session.row.expect("the row"),
            None,
            Vec::new(),
            None,
            "read".to_string(),
            "test-profile".to_string(),
        )
        .await
        .expect("a sub-agent's session");
    (child, lock.expect("its lock"))
}

/// A delete of a resident session whose sub-agent another holder has open is refused as locked
/// and deletes nothing: the delete takes every row of the tree, so it takes the lock of each first,
/// as a delete of a session nobody holds does.
#[tokio::test(start_paused = true)]
async fn a_delete_whose_sub_agent_another_holds_is_refused_and_deletes_nothing() {
    let session = Setup::new(Vec::new()).open().await;
    let row = session.row.expect("the row");
    let (child, held) = a_sub_agent_held_elsewhere(&session).await;
    let refused = within(session.handle.delete()).await;
    assert!(
        matches!(refused, Err(MekaError::SessionLocked(locked)) if locked == child),
        "{refused:?}"
    );
    for id in [row, child] {
        assert!(
            session.store.session_exists(id).await.expect("reads"),
            "{id} stays"
        );
    }
    drop(held);
}

/// A delete refused for a sub-agent another holder has open is refused where it is admitted, ahead
/// of the release it begins with: the session serves on, its observers are told nothing, and the
/// same delete goes through once the holder lets go.
#[tokio::test(start_paused = true)]
async fn a_delete_refused_for_a_sub_agent_another_holds_lets_nothing_of_the_session_go() {
    let session = Setup::new(Vec::new()).open().await;
    let row = session.row.expect("the row");
    let (child, held) = a_sub_agent_held_elsewhere(&session).await;
    let mut events = watch(&session.handle).await;
    let refused = within(session.handle.delete()).await;
    assert!(
        matches!(refused, Err(MekaError::SessionLocked(locked)) if locked == child),
        "{refused:?}"
    );
    let status = within(session.handle.status())
        .await
        .expect("the session serves on");
    assert_eq!(status.state, SessionState::Idle);
    let told = waiting(&mut events);
    assert!(told.is_empty(), "nothing was let go or stopped: {told:?}");

    drop(held);
    within(session.handle.delete()).await.expect("deleted");
    for id in [row, child] {
        assert!(
            !session.store.session_exists(id).await.expect("reads"),
            "{id} is gone"
        );
    }
}

/// A delete holds the lock of each sub-agent nothing runs from where it is admitted until the rows
/// go, and the delete that then runs under them takes none of them a second time: a second lock on
/// one this process holds would refuse the session its own tree.
#[tokio::test(start_paused = true)]
async fn a_delete_runs_under_the_sub_agents_locks_it_asked_for_as_it_was_admitted() {
    let session = Setup::new(Vec::new()).open().await;
    let row = session.row.expect("the row");
    let (child, lock) = a_sub_agent_held_elsewhere(&session).await;
    drop(lock);
    within(session.handle.delete()).await.expect("deleted");
    for id in [row, child] {
        assert!(
            !session.store.session_exists(id).await.expect("reads"),
            "{id} is gone"
        );
    }
}

/// A session let go for idleness whose sub-agent another holder has open is not deleted, nor is
/// the sub-agent.
#[tokio::test(start_paused = true)]
async fn a_session_let_go_for_idleness_whose_sub_agent_another_holds_is_not_deleted() {
    let session = Setup::new(Vec::new())
        .idle_after(Duration::from_secs(60))
        .deleting_when_idle()
        .open()
        .await;
    let row = session.row.expect("the row");
    let (child, held) = a_sub_agent_held_elsewhere(&session).await;
    let mut events = watch(&session.handle).await;
    until_closed(&mut events).await;
    for id in [row, child] {
        assert!(
            session.store.session_exists(id).await.expect("reads"),
            "{id} stays"
        );
    }
    drop(held);
}

/// A rewind of more turns than a resident session's conversation holds is refused, naming how
/// many it holds, and nothing is cut or told.
#[tokio::test(start_paused = true)]
async fn a_resident_rewind_of_more_turns_than_it_holds_is_refused_and_tells_nothing() {
    let session = Setup::new(replies(&["one", "two"])).open().await;
    let mut events = watch(&session.handle).await;
    a_turn(&session, &mut events, "first").await;
    a_turn(&session, &mut events, "second").await;

    let too_many = RewindTo::Turns(std::num::NonZeroUsize::new(5).expect("five"));
    let refused = within(session.handle.rewind(too_many, None))
        .await
        .map(drop);
    assert!(
        matches!(refused, Err(MekaError::TooFewTurns { turns: 2 })),
        "{refused:?}"
    );
    assert!(waiting(&mut events).is_empty(), "nothing is told");
}

/// A fork and a compaction are activity for the idle clock, as what is asked and whatever it is
/// answered: a session asked for either is let go its idle time after it. No slot is free, so the
/// compaction is refused at the cap, which leaves what it asked as all that can count.
#[tokio::test(start_paused = true)]
async fn a_fork_and_a_compaction_are_activity_for_the_idle_clock() {
    let idle = Duration::from_secs(60);
    for command in ["fork", "compact"] {
        let session = Setup::new(Vec::new())
            .idle_after(idle)
            .slots(Capped::at(0))
            .open()
            .await;
        let mut events = watch(&session.handle).await;
        tokio::time::advance(idle / 2).await;
        let asked_at = tokio::time::Instant::now();
        if command == "fork" {
            within(session.handle.fork(Fork::default()))
                .await
                .expect("forked");
        } else {
            let refused = within(session.handle.compact(Compact::default()))
                .await
                .map(drop);
            assert!(
                matches!(refused, Err(MekaError::TooManyTurns { .. })),
                "{refused:?}"
            );
        }
        loop {
            if matches!(*next(&mut events).await.event, Event::Closed) {
                break;
            }
        }
        assert_eq!(asked_at.elapsed(), idle, "{command}");
    }
}

/// What waits for the session opens its turn behind an edit that was refused, as behind one that
/// was made.
#[tokio::test(start_paused = true)]
async fn an_item_waiting_opens_its_turn_behind_an_edit_that_was_refused() {
    let session = Setup::new(replies(&["one", "read"])).open().await;
    let row = session.row.expect("the row");
    let mut events = watch(&session.handle).await;
    a_turn(&session, &mut events, "first").await;
    // Left in the store with no word to the session, as another process leaves one.
    let left = left_for(
        &session.store,
        row,
        meka_base::conversation::InboxClass::Followup,
    )
    .await;

    let too_many = RewindTo::Turns(std::num::NonZeroUsize::new(5).expect("five"));
    let refused = within(session.handle.rewind(too_many, None))
        .await
        .map(drop);
    assert!(
        matches!(refused, Err(MekaError::TooFewTurns { .. })),
        "{refused:?}"
    );
    let (seen, ended) = until_ended(&mut events).await;
    let opened = seen.iter().find_map(|event| match &**event {
        Event::Turn(TurnEvent::Started(opening)) => Some(opening.opened_on.clone()),
        _ => None,
    });
    assert_eq!(opened, Some(OpenedOn::Inbox { items: vec![left] }));
    assert_eq!(ended.ending.status, TurnStatus::Succeeded);
}

// What an inbox change is told from: the write that made it, in the order the writes were made.

/// The changes to `id` among `seen`, each as the state it left and the state it is in.
fn changes_of(seen: &[Arc<Event>], id: Uuid) -> Vec<(Option<InboxState>, InboxState)> {
    inbox_changes(seen)
        .into_iter()
        .filter(|(changed, ..)| *changed == id)
        .map(|(_, was, state)| (was, state))
        .collect()
}

/// A delivery is told delivered even when the turn takes its prompt back at once: each change is
/// told as its write left the item, and the take-back says it was delivered. The turn's first
/// request is cut by an interrupt, which the cut delivers with nothing kept, and its next one
/// fails, so its prompt is taken back. The session takes the delivery's report before it answers
/// the boundary's take that leads to the take-back, both on its one channel, so no hold can put
/// the take-back's write ahead of that report.
#[tokio::test(start_paused = true)]
async fn a_delivery_is_told_delivered_when_the_turn_takes_its_prompt_back_at_once() {
    let gate = CancellationToken::new();
    let session = Setup::new(vec![
        vec![
            MockEvent::ThinkingProgress {
                estimated_tokens: Some(2),
            },
            MockEvent::Hold { gate: gate.clone() },
        ],
        vec![MockEvent::FailExhausted {
            message: "down".to_string(),
            resets_after_secs: None,
        }],
        text_round("read it"),
    ])
    .open()
    .await;
    let row = session.row.expect("the row");
    let peer = left_for(
        &session.store,
        row,
        meka_base::conversation::InboxClass::Followup,
    )
    .await;
    let mut events = watch(&session.handle).await;
    session.handle.wake();
    requests_reach(&session.provider, 1).await;
    interrupt(&session).await;
    let (seen, ended) = until_ended(&mut events).await;
    assert!(ended.prompt_withdrawn, "the prompt was taken back");
    let changes = changes_of(&seen, peer);
    assert_eq!(
        changes.get(..3),
        Some(
            &[
                (Some(InboxState::Pending), InboxState::Appended),
                (Some(InboxState::Appended), InboxState::Delivered),
                (Some(InboxState::Delivered), InboxState::Pending),
            ][..]
        ),
        "{changes:?}"
    );
}

/// An item left through the handle as a turn opens, which the opening takes before the session
/// has told it, is told waiting as its enqueue left it, then appended as the opening's save did.
#[tokio::test(start_paused = true)]
async fn an_item_left_as_a_turn_opens_is_told_waiting_before_appended() {
    let (announced, open) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let trap = Trap::at(Spot::EventSave, Act::Tell);
    let session = Setup::new(vec![text_round("read it")])
        .held_after_turn_started(Arc::clone(&announced), Arc::clone(&open))
        .trapped(Arc::clone(&trap))
        .open()
        .await;
    let mut events = watch(&session.handle).await;
    let started = session.handle.start(says("go"));
    within(announced.notified()).await;
    let (wrote, go_on) = session.handle.hold_at_for_test(HeldAt::Enqueued);
    let enqueued = session.handle.enqueue(followup("as the turn opens"));
    within(wrote).await.expect("the enqueue wrote");
    open.notify_one();
    within(trap.reached.notified()).await;
    drop(go_on);
    let enqueued = within(enqueued).await.expect("enqueued");
    within(started).await.expect("started");
    let (seen, ended) = until_ended(&mut events).await;
    assert_eq!(ended.ending.status, TurnStatus::Succeeded);
    let changes = changes_of(&seen, enqueued.item.id);
    assert_eq!(
        changes.get(..2),
        Some(
            &[
                (None, InboxState::Pending),
                (Some(InboxState::Pending), InboxState::Appended),
            ][..]
        ),
        "{changes:?}"
    );
}

/// Queue the next fire of `row`'s schedule, an hourly one made for it the first time, as a sweep
/// that fired it does: an occurrence joins the fire that waits, under a new id.
pub(crate) async fn fire_next(store: &Store, row: Uuid) -> meka_store::inbox::QueuedFire {
    let schedules = store.schedule_store();
    let now = store.clock().now();
    let listed = schedules.list_schedules(row).await.expect("listed");
    let schedule = match listed.into_iter().next() {
        Some(schedule) => schedule,
        None => {
            let schedule = meka_base::schedule::Schedule {
                id: Uuid::new_v4().to_string(),
                session_id: row,
                timing: meka_base::schedule::Timing::parse_every("1h").expect("a timing"),
                prompt: "check the build".to_string(),
                gate: None,
                created_at: now,
                last_fired_at: None,
                next_fire_at: now,
                attempts: 0,
            };
            schedules
                .create_schedule(&schedule, usize::MAX)
                .await
                .expect("created");
            schedule
        }
    };
    let hour = chrono::Duration::hours(1);
    assert!(
        schedules
            .claim_occurrence(&schedule.id, schedule.next_fire_at, "test", now, now + hour)
            .await
            .expect("claimed"),
        "the occurrence is takeable"
    );
    let fire = meka_base::inbox::Fire {
        schedule_id: schedule.id.clone(),
        gate_output: None,
        occurrences: 1,
        due_at: schedule.next_fire_at,
        fired_at: now,
    };
    match schedules
        .queue_fire(
            &schedule,
            "test",
            Some(schedule.next_fire_at + hour),
            None,
            fire,
        )
        .await
        .expect("queued")
    {
        meka_store::schedule::ClaimClosed::Yes(queued) => queued,
        closed => panic!("the fire is queued: {closed:?}"),
    }
}

/// A fire a turn in flight takes at a round's boundary before the session is told of it is told as
/// arrived by the round's write, ahead of the change that takes it; the message that follows, the
/// fire read by then, tells nothing.
#[tokio::test(start_paused = true)]
async fn a_fire_a_round_takes_before_it_is_told_is_told_once_ahead_of_its_change() {
    let (gate, rounds) = gated("noted");
    let session = Setup::new(rounds)
        .tools(vec![Arc::clone(&gate) as Arc<dyn meka_tools::Tool>])
        .open()
        .await;
    let row = session.row.expect("the row");
    let mut events = watch(&session.handle).await;
    within(session.handle.start(says("pass the gate")))
        .await
        .expect("admitted");
    within(gate.reached.notified()).await;
    let fire = fire_next(&session.store, row).await;
    gate.open.notify_one();
    let (mut seen, ended) = until_ended(&mut events).await;
    assert_eq!(ended.ending.status, TurnStatus::Succeeded, "{ended:?}");
    within(session.handle.arrived(fire.item_id))
        .await
        .expect("settled");
    seen.extend(waiting(&mut events));
    let changes = changes_of(&seen, fire.item_id);
    assert_eq!(
        changes.first(),
        Some(&(None, InboxState::Appended)),
        "told as arrived first: {changes:?}"
    );
    assert_eq!(
        changes.iter().filter(|(was, _)| was.is_none()).count(),
        1,
        "and once: {changes:?}"
    );
    assert!(
        changes.contains(&(Some(InboxState::Appended), InboxState::Delivered)),
        "the round carried it: {changes:?}"
    );
}

/// The write of the round that takes a fire nobody has told takes the fire's note as it answers,
/// on the turn's side, and tells the fire ahead of its own report: a message that says the fire
/// was queued, read between the write and the report, finds no note and tells nothing more. Were
/// the note taken where the session reads the report, a message read first, the fire delivered by
/// then, would drop it, and nobody would tell the fire.
#[tokio::test(start_paused = true)]
async fn a_round_s_write_takes_the_note_of_a_fire_it_took_and_tells_it_once() {
    let trap = Trap::at(Spot::RoundsSave, Act::HoldBeforeItsReport);
    let (gate, rounds) = gated("noted");
    let session = Setup::new(rounds)
        .tools(vec![Arc::clone(&gate) as Arc<dyn meka_tools::Tool>])
        .trapped(Arc::clone(&trap))
        .open()
        .await;
    let row = session.row.expect("the row");
    let mut events = watch(&session.handle).await;
    within(session.handle.start(says("pass the gate")))
        .await
        .expect("admitted");
    within(gate.reached.notified()).await;
    let fire = fire_next(&session.store, row).await;
    gate.open.notify_one();
    within(trap.reached.notified()).await;
    assert_eq!(
        item(&session.store, fire.item_id).await.state(),
        InboxState::Appended,
        "the round's write took the fire"
    );
    assert_eq!(
        session
            .store
            .scheduler_memory()
            .take_untold_fire(fire.item_id),
        None,
        "and its note, ahead of its report"
    );
    within(session.handle.arrived(fire.item_id))
        .await
        .expect("settled");
    trap.open.notify_one();
    let (seen, ended) = until_ended(&mut events).await;
    assert_eq!(ended.ending.status, TurnStatus::Succeeded, "{ended:?}");
    let changes = changes_of(&seen, fire.item_id);
    assert_eq!(
        changes.get(..2),
        Some(
            &[
                (None, InboxState::Appended),
                (Some(InboxState::Pending), InboxState::Appended),
            ][..]
        ),
        "told as arrived, then as the round took it: {changes:?}"
    );
    assert_eq!(
        changes.iter().filter(|(was, _)| was.is_none()).count(),
        1,
        "and once: {changes:?}"
    );
}

/// A fire that joins one tried before and waiting past the ceiling is given up on as the session
/// wakes; nobody having told it, the wake tells it as arrived first, with the fire it took the
/// place of.
#[tokio::test(start_paused = true)]
async fn a_fire_given_up_on_as_the_session_wakes_is_told_as_arrived_first() {
    let session = Setup::new(Vec::new()).gated_by_a_server_down().open().await;
    let row = session.row.expect("the row");
    let first = fire_next(&session.store, row).await;
    session.handle.wake();
    within(session.handle.status()).await.expect("status");
    assert_eq!(item(&session.store, first.item_id).await.attempts, 1);
    tokio::time::advance(CEILING + Duration::from_secs(1)).await;
    let joined = fire_next(&session.store, row).await;
    assert_eq!(joined.replaces, Some(first.item_id), "it joined the first");
    let mut events = watch(&session.handle).await;
    session.handle.wake();
    within(session.handle.status()).await.expect("status");
    let told: Vec<(Option<InboxState>, InboxState, Option<Uuid>)> = waiting(&mut events)
        .iter()
        .filter_map(|event| match &**event {
            Event::Inbox(change) if change.item.id == joined.item_id => {
                Some((change.was, change.item.state(), change.replaces))
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        told,
        [
            (None, InboxState::Pending, Some(first.item_id)),
            (Some(InboxState::Pending), InboxState::Withdrawn, None)
        ],
        "arrived, then given up on"
    );
}

/// A fire's message that finds the fire gone under its id, an occurrence having joined it under
/// another, tells nothing and leaves no note of the id that is gone; the fire is told under the
/// id it has, with the one it took the place of.
#[tokio::test(start_paused = true)]
async fn a_message_for_a_fire_an_occurrence_joined_leaves_no_note_of_it() {
    let session = Setup::new(vec![text_round("checked")]).open().await;
    let row = session.row.expect("the row");
    let first = fire_next(&session.store, row).await;
    let joined = fire_next(&session.store, row).await;
    assert_eq!(joined.replaces, Some(first.item_id), "it joined the first");
    let mut events = watch(&session.handle).await;
    within(session.handle.arrived(first.item_id))
        .await
        .expect("settled");
    let (seen, ended) = until_ended(&mut events).await;
    assert_eq!(ended.ending.status, TurnStatus::Succeeded, "{ended:?}");
    let arrived: Vec<(Uuid, Option<Uuid>)> = seen
        .iter()
        .filter_map(|event| match &**event {
            Event::Inbox(change) if change.was.is_none() => Some((change.item.id, change.replaces)),
            _ => None,
        })
        .collect();
    assert_eq!(arrived, [(joined.item_id, Some(first.item_id))]);
    assert_eq!(
        session
            .store
            .scheduler_memory()
            .take_untold_fire(first.item_id),
        None,
        "no note is left of the id that is gone"
    );
}

/// A fire a person's turn carries in its opening before the session is told of it is told as
/// arrived by the opening's write, ahead of the change that takes it; the message that follows,
/// the fire read by then, tells nothing.
#[tokio::test(start_paused = true)]
async fn a_fire_an_opening_carries_before_it_is_told_is_told_once_ahead_of_its_change() {
    let session = Setup::new(vec![text_round("read it")]).open().await;
    let row = session.row.expect("the row");
    let fire = fire_next(&session.store, row).await;
    let mut events = watch(&session.handle).await;
    within(session.handle.start(says("and?")))
        .await
        .expect("admitted");
    let (mut seen, ended) = until_ended(&mut events).await;
    assert_eq!(ended.ending.status, TurnStatus::Succeeded, "{ended:?}");
    within(session.handle.arrived(fire.item_id))
        .await
        .expect("settled");
    seen.extend(waiting(&mut events));
    let changes = changes_of(&seen, fire.item_id);
    assert_eq!(
        changes.get(..2),
        Some(
            &[
                (None, InboxState::Appended),
                (Some(InboxState::Pending), InboxState::Appended),
            ][..]
        ),
        "told as arrived, then as the opening took it: {changes:?}"
    );
    assert_eq!(
        changes.iter().filter(|(was, _)| was.is_none()).count(),
        1,
        "and once: {changes:?}"
    );
}

/// A fire a failed turn puts off is told put off, as the put-off left it, though an occurrence
/// joins it under a new id before the put-off is told. The wake that takes the fire tells it as
/// arrived first, nobody having told it.
#[tokio::test(start_paused = true)]
async fn a_put_off_fire_is_told_when_an_occurrence_joins_it() {
    let session = Setup::new(Vec::new()).gated_by_a_server_down().open().await;
    let row = session.row.expect("the row");
    let fire = fire_next(&session.store, row).await;
    let mut events = watch(&session.handle).await;
    let (put_off, go_on) = session.handle.hold_at_for_test(HeldAt::PutOff);
    session.handle.wake();
    within(put_off).await.expect("the fire is put off");
    let joined = fire_next(&session.store, row).await;
    assert_eq!(
        joined.replaces,
        Some(fire.item_id),
        "the occurrence joined it"
    );
    drop(go_on);
    within(session.handle.status()).await.expect("status");
    let told: Vec<(Option<InboxState>, InboxState, u32)> = waiting(&mut events)
        .iter()
        .filter_map(|event| match &**event {
            Event::Inbox(change) if change.item.id == fire.item_id => {
                Some((change.was, change.item.state(), change.item.attempts))
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        told,
        [
            (None, InboxState::Pending, 0),
            (Some(InboxState::Pending), InboxState::Pending, 1)
        ],
        "arrived, then put off, its attempt counted"
    );
}

/// A fire an occurrence joins while its turn opens, after the session read it and before the
/// opening takes it, has another id by the time the turn fails, and the session deals with it under
/// that one: it is given up or put off, not left due to open the same turn again at once. The
/// session's task wakes on what waits as it publishes a turn's end, before it reads a command
/// again, so a status asked after the end is answered after that wake.
#[tokio::test(start_paused = true)]
async fn a_fire_joined_while_its_turn_starts_is_dealt_with_under_the_id_it_has_then() {
    let trap = Trap::at(Spot::TurnsRow, Act::Hold);
    let session = Setup::new(vec![vec![MockEvent::Fail {
        message: "the provider fell over".to_string(),
    }]])
    .trapped(Arc::clone(&trap))
    .open()
    .await;
    let row = session.row.expect("the row");
    let first = fire_next(&session.store, row).await.item_id;
    let mut events = watch(&session.handle).await;
    session.handle.wake();
    within(trap.reached.notified()).await;
    let joined = fire_next(&session.store, row).await;
    assert_eq!(
        joined.replaces,
        Some(first),
        "an occurrence joined the fire"
    );
    assert_ne!(joined.item_id, first, "the joined fire has another id");
    trap.open.notify_one();
    let (_, ended) = until_ended(&mut events).await;
    assert_eq!(
        ended.ending.status,
        TurnStatus::Failed,
        "the turn opened on the fire and failed: {ended:?}"
    );
    let fire = item(&session.store, joined.item_id).await;
    assert!(
        fire.state() == InboxState::Withdrawn
            || fire
                .not_before
                .is_some_and(|at| at > session.store.clock().now()),
        "the fire is given up or put off, under the id it has now: {fire:?}"
    );
    // Answered after the wake that follows the end: a turn opened on the fire again is running
    // then, or has been announced.
    let status = within(session.handle.status()).await.expect("status");
    let since = waiting(&mut events);
    assert!(
        status.state == SessionState::Idle && !since.iter().any(|event| is_started(event)),
        "no turn opens on the fire again at once: {:?}, {since:?}",
        status.state
    );
}

/// An item whose text a compaction carried to disk, its prompt's own save having failed, is told
/// appended as the stamp that follows the compaction left it.
#[tokio::test(start_paused = true)]
async fn an_item_a_compaction_carried_is_told_appended() {
    let body = "x".repeat(4_000);
    let session = Setup::new(vec![text_round("summary"), text_round("read it")])
        .seeded(vec![
            Message::user(format!("earlier {body}")),
            Message::assistant_text(format!("earlier answer {body}")),
        ])
        .compacting_on_a_window_of(2_000)
        .trapped(Trap::at(Spot::EventSave, Act::Refuse))
        .open()
        .await;
    let row = session.row.expect("the row");
    let peer = left_for(
        &session.store,
        row,
        meka_base::conversation::InboxClass::Followup,
    )
    .await;
    let mut events = watch(&session.handle).await;
    session.handle.wake();
    let (seen, ended) = until_ended(&mut events).await;
    assert_eq!(ended.ending.status, TurnStatus::Succeeded);
    assert!(
        seen.iter().any(|event| matches!(
            &**event,
            Event::Recorded(Recorded {
                row: Row::Compaction { .. },
                ..
            })
        )),
        "the compaction ran: {seen:?}"
    );
    assert_eq!(changes_of(&seen, peer), [
        (Some(InboxState::Pending), InboxState::Appended),
        (Some(InboxState::Appended), InboxState::Delivered),
    ]);
}

/// A turn whose prompt never reached the store and whose request failed offers its item again
/// without changing its state, which is told to nobody: what is told of it is the put-off alone.
#[tokio::test(start_paused = true)]
async fn a_failed_turn_whose_prompt_never_saved_tells_only_the_put_off() {
    let session = Setup::new(vec![vec![MockEvent::Fail {
        message: "the provider fell over".to_string(),
    }]])
    .trapped(Trap::at(Spot::EventSave, Act::Refuse))
    .open()
    .await;
    let row = session.row.expect("the row");
    let peer = left_for(
        &session.store,
        row,
        meka_base::conversation::InboxClass::Followup,
    )
    .await;
    let mut events = watch(&session.handle).await;
    session.handle.wake();
    let (seen, ended) = until_ended(&mut events).await;
    assert_eq!(ended.ending.status, TurnStatus::Failed);
    within(session.handle.status()).await.expect("status");
    let mut told: Vec<Arc<Event>> = seen;
    told.extend(waiting(&mut events));
    let changes: Vec<&InboxChange> = told
        .iter()
        .filter_map(|event| match &**event {
            Event::Inbox(change) if change.item.id == peer => Some(change),
            _ => None,
        })
        .collect();
    assert!(
        matches!(changes.as_slice(), [change] if change.failure.is_some()),
        "only what the session made of the failure is told: {changes:?}"
    );
}

/// A session whose turn, opened on an item and stopped while the model thought, has written its
/// take-back, which the sink holds between the write and its report until `trap` is opened: the
/// session, the trap, the item, and what was seen so far.
async fn at_a_take_back(setup: Setup) -> (Opened, Arc<Trap>, Uuid, Subscription, Vec<Arc<Event>>) {
    let gate = CancellationToken::new();
    let trap = Trap::at(Spot::ResetsSave, Act::HoldBeforeItsReport);
    let session = Setup {
        rounds: vec![vec![
            MockEvent::ThinkingProgress {
                estimated_tokens: Some(2),
            },
            MockEvent::Hold { gate: gate.clone() },
        ]],
        ..setup
    }
    .trapped(Arc::clone(&trap))
    .open()
    .await;
    let row = session.row.expect("the row");
    let peer = left_for(
        &session.store,
        row,
        meka_base::conversation::InboxClass::Followup,
    )
    .await;
    let mut events = watch(&session.handle).await;
    session.handle.wake();
    let seen = seen_until(&mut events, |event| matches!(event, Event::Part(_))).await;
    within(session.handle.stop(None)).await.expect("stopped");
    within(trap.reached.notified()).await;
    (session, trap, peer, events, seen)
}

/// A turn stopped while the model thought, whose take-back the sink holds between its write and
/// its report, and a withdrawal of the item it took back, made meanwhile through the handle.
/// Answers what was seen, once the turn has ended, and whether the withdrawal was answered while
/// the sink still held the take-back's report.
async fn withdrawn_during_a_take_back(setup: Setup, fill: bool) -> (Uuid, Vec<Arc<Event>>, bool) {
    let (session, trap, peer, mut events, mut seen) = at_a_take_back(setup).await;
    let (waits, go_on) = session.handle.hold_at_for_test(HeldAt::OrderHeld);
    drop(go_on);
    let withdrawn = session.handle.withdraw(peer);
    tokio::pin!(withdrawn);
    let early = within(async {
        tokio::select! {
            answered = &mut withdrawn => Some(answered),
            _ = waits => None,
        }
    })
    .await;
    let answered_early = early.is_some();
    if fill {
        let notice = || {
            Report::Event(Box::new(Event::Notice(crate::event::Notice {
                level: meka_base::ports::NoticeLevel::Info,
                text: "filler".to_string(),
                kind: crate::event::NoticeKind::Advisory,
            })))
        };
        while session.reports.try_send(notice()).is_ok() {}
    }
    trap.open.notify_one();
    let answered = match early {
        Some(answered) => answered,
        None => within(withdrawn).await,
    };
    answered.expect("withdrawn");
    let (rest, _) = until_ended(&mut events).await;
    seen.extend(rest);
    (peer, seen, answered_early)
}

/// A withdrawal through the handle while the sink holds a take-back's report waits for it, so
/// what is told last of the item is that it was withdrawn.
#[tokio::test(start_paused = true)]
async fn a_withdrawal_during_a_take_back_is_told_last() {
    let (peer, seen, answered_early) =
        withdrawn_during_a_take_back(Setup::new(Vec::new()), false).await;
    let changes = changes_of(&seen, peer);
    assert_eq!(
        changes.get(changes.len().saturating_sub(2)..),
        Some(
            &[
                (Some(InboxState::Delivered), InboxState::Pending),
                (Some(InboxState::Pending), InboxState::Withdrawn),
            ][..]
        ),
        "{changes:?}"
    );
    assert!(
        !answered_early,
        "the withdrawal waited for the take-back's report"
    );
}

/// A cancel of a schedule through its session while the sink holds a take-back's report of the
/// schedule's fire waits for that report: what is told last of the fire is that it was withdrawn.
#[tokio::test(start_paused = true)]
async fn a_schedule_cancel_during_a_take_back_is_told_last() {
    let gate = CancellationToken::new();
    let trap = Trap::at(Spot::ResetsSave, Act::HoldBeforeItsReport);
    let session = Setup::new(vec![vec![
        MockEvent::ThinkingProgress {
            estimated_tokens: Some(2),
        },
        MockEvent::Hold { gate: gate.clone() },
    ]])
    .trapped(Arc::clone(&trap))
    .open()
    .await;
    let row = session.row.expect("the row");
    let fire = fire_next(&session.store, row).await.item_id;
    let schedule = session
        .store
        .schedule_store()
        .list_schedules(row)
        .await
        .expect("listed")
        .remove(0);
    let mut events = watch(&session.handle).await;
    session.handle.wake();
    let mut seen = seen_until(&mut events, |event| matches!(event, Event::Part(_))).await;
    within(session.handle.stop(None)).await.expect("stopped");
    within(trap.reached.notified()).await;
    let (waits, go_on) = session.handle.hold_at_for_test(HeldAt::OrderHeld);
    drop(go_on);
    let canceled = session.handle.cancel_schedule(schedule.id.clone());
    tokio::pin!(canceled);
    let early = within(async {
        tokio::select! {
            answered = &mut canceled => Some(answered),
            _ = waits => None,
        }
    })
    .await;
    let answered_early = early.is_some();
    trap.open.notify_one();
    let answered = match early {
        Some(answered) => answered,
        None => within(canceled).await,
    };
    assert_eq!(answered.expect("canceled").id, schedule.id);
    let (rest, _) = until_ended(&mut events).await;
    seen.extend(rest);
    let changes = changes_of(&seen, fire);
    assert_eq!(
        changes.get(changes.len().saturating_sub(2)..),
        Some(
            &[
                (Some(InboxState::Delivered), InboxState::Pending),
                (Some(InboxState::Pending), InboxState::Withdrawn),
            ][..]
        ),
        "{changes:?}"
    );
    assert!(
        !answered_early,
        "the cancel waited for the take-back's report"
    );
}

/// A withdrawal waiting for the sink takes what the channel holds meanwhile, so a turn's side
/// that cannot send because the channel is full never waits on it.
#[tokio::test(start_paused = true)]
async fn a_withdrawal_waiting_for_the_sink_takes_what_the_turn_sends_meanwhile() {
    let (peer, seen, _) =
        withdrawn_during_a_take_back(Setup::new(Vec::new()).holding(1), true).await;
    assert_eq!(
        changes_of(&seen, peer).last(),
        Some(&(Some(InboxState::Pending), InboxState::Withdrawn))
    );
}

/// A withdrawal that comes to the write order once the sink has sent a take-back's report and let
/// the order go, the report still in the channel, takes the report first: what is told last of the
/// item is that it was withdrawn.
#[tokio::test(start_paused = true)]
async fn a_withdrawal_takes_what_the_channel_holds_once_it_has_the_order() {
    let (session, trap, peer, mut events, mut seen) = at_a_take_back(Setup::new(Vec::new())).await;
    let (waits, go_on) = session.handle.hold_at_for_test(HeldAt::OrderHeld);
    let withdrawn = session.handle.withdraw(peer);
    within(waits)
        .await
        .expect("the withdrawal finds the order held");
    trap.open.notify_one();
    within(trap.reached.notified()).await;
    drop(go_on);
    within(withdrawn).await.expect("withdrawn");
    let (rest, _) = until_ended(&mut events).await;
    seen.extend(rest);
    let changes = changes_of(&seen, peer);
    assert_eq!(
        changes.get(changes.len().saturating_sub(2)..),
        Some(
            &[
                (Some(InboxState::Delivered), InboxState::Pending),
                (Some(InboxState::Pending), InboxState::Withdrawn),
            ][..]
        ),
        "{changes:?}"
    );
}

/// A turn whose task dies once its prompt's save has stamped its items, before the engine saw the
/// save answered, and whose log the settle cannot read, offers the items again without a row: each
/// is told pending again, with what it was.
#[tokio::test(start_paused = true)]
async fn a_dead_turn_s_reset_without_a_row_tells_each_item_pending_again() {
    let trap = Trap::at(Spot::EventSave, Act::HoldThenDie);
    let session = Setup::new(vec![text_round("never asked")])
        .trapped(Arc::clone(&trap))
        .open()
        .await;
    let row = session.row.expect("the row");
    let peer = left_for(
        &session.store,
        row,
        meka_base::conversation::InboxClass::Followup,
    )
    .await;
    let mut events = watch(&session.handle).await;
    session.handle.wake();
    within(trap.reached.notified()).await;
    assert_eq!(
        item(&session.store, peer).await.state(),
        InboxState::Appended
    );
    break_reads(&session.store).await;
    trap.open.notify_one();
    let (seen, ended) = until_ended(&mut events).await;
    restore_reads(&session.store).await;
    assert_eq!(ended.ending.status, TurnStatus::Failed);
    assert!(session.provider.streams().is_empty(), "no request was sent");
    let changes = changes_of(&seen, peer);
    assert!(
        changes.contains(&(Some(InboxState::Appended), InboxState::Pending)),
        "{changes:?}"
    );
}

/// An observer that misses nothing is handed a round longer than a buffer whole, though it read
/// none of it as it streamed, where one beside it that reads no faster is told of its gap.
#[tokio::test(start_paused = true)]
async fn an_observer_that_misses_nothing_is_handed_a_flood_whole() {
    let between = CancellationToken::new();
    let mut round = streaming(0..200, Some(&between));
    round.pop();
    round.extend(streaming(200..FLOOD, None));
    let session = Setup::new(vec![round]).open().await;
    let (mut whole, _) = attach(&session.handle, Observer {
        misses_nothing: true,
        ..Observer::default()
    })
    .await;
    let (mut reading, _) = attach(&session.handle, Observer::default()).await;
    within(session.handle.start(holding_on("flood")))
        .await
        .expect("admitted");
    seen_until(&mut reading, |event| says_words(event, "199 ")).await;
    between.cancel();
    let (_, ended) = until_ended(&mut reading).await;
    assert_eq!(ended.ending.status, TurnStatus::Succeeded);
    let (seen, _) = until_ended(&mut whole).await;
    assert!(
        seen.iter()
            .all(|event| !matches!(**event, Event::Gap { .. })),
        "it is told of no gap"
    );
    let words: Vec<String> = (0..FLOOD).map(|n| format!("{n} ")).collect();
    let said: Vec<&String> = words
        .iter()
        .filter(|words| seen.iter().any(|event| says_words(event, words)))
        .collect();
    assert_eq!(said.len(), FLOOD, "every word reached it");
}

// A connected MCP server.

/// A session whose client shows elicitations and does not come back to answer.
const SHOWS_ELICITATIONS: ClientAnswers = ClientAnswers {
    approvals: true,
    elicitations: true,
    on_return: false,
    shows_reasoning: false,
};

/// An observer that shows elicitations of both kinds.
fn showing_elicitations() -> Observer {
    Observer {
        elicits: Some(crate::observer::ElicitationKinds::BOTH),
        ..Observer::default()
    }
}

/// The stub serving `search`, which asks a form's question before it answers, and sends progress
/// on each request of the call when `progress` says so.
async fn asking_stub(progress: bool) -> McpStub {
    McpStub::connected(serde_json::json!({
        "tools": ["search"],
        "progress": progress,
        "elicit": {
            "message": "Name?",
            "schema": {"type": "object", "properties": {"name": {"type": "string"}}},
        },
    }))
    .await
}

/// An acceptance of a form, as an observer answers one.
fn accepted() -> PromptAnswer {
    PromptAnswer::Elicitation(meka_base::ports::ElicitationResponse::Accept {
        content: Some(serde_json::json!({"name": "Ada"})),
    })
}

/// A call to a connected server shows the progress the server sends on the call's result part, to
/// an observer of the session. The server's question holds the call in flight until the progress
/// is seen: rmcp handles a notification on a task of its own, unordered against the call's answer,
/// so a call answered at once could end before its progress is handled.
#[tokio::test]
async fn a_call_to_a_connected_mcp_server_shows_its_progress_on_the_calls_result_part() {
    let stub = asking_stub(true).await;
    let session = Setup::new(vec![
        tool_round(vec![call("c1", "mcp__stub__search", serde_json::json!({}))]),
        text_round("done"),
    ])
    .connected_to(&stub)
    .asking(SHOWS_ELICITATIONS)
    .open()
    .await;
    let (mut events, _) = attach(&session.handle, showing_elicitations()).await;
    within(session.handle.start(says("search")))
        .await
        .expect("admitted");
    let mut result = None;
    let mut progressed = false;
    let mut asked = None;
    loop {
        let event = next(&mut events).await.event;
        match &*event {
            Event::Part(PartEvent::Started {
                part,
                kind: PartKind::ToolResult { call },
            }) if call == "c1" => result = Some(*part),
            Event::Part(PartEvent::Delta {
                part,
                delta: PartDelta::Progress { server, tool, .. },
            }) => {
                assert_eq!(Some(*part), result, "on the call's result part");
                assert_eq!((server.as_str(), tool.as_str()), ("stub", "search"));
                progressed = true;
            }
            Event::Prompt(PromptEvent::Opened(prompt)) => asked = Some(prompt.id),
            Event::Turn(TurnEvent::Ended(_)) => break,
            _ => {}
        }
        if progressed && let Some(prompt) = asked.take() {
            within(session.handle.answer(events.id(), prompt, accepted()))
                .await
                .expect("answered");
        }
    }
    assert!(progressed, "the call's progress was shown");
}

/// A call sent to the background shows no progress: its call returned when it detached, and an id
/// that names it would name a later call the provider gives the same id. The later call here,
/// `gate`, takes the id while the run's second request is in flight, behind the question the
/// server asks the run; the log says when the run's progress was handled.
#[cfg(unix)]
#[tokio::test]
async fn a_call_to_a_connected_mcp_server_in_the_background_shows_no_progress() {
    let logs = meka_base::streams::capture::capture_logs(tracing::Level::INFO);
    let stub = asking_stub(true).await;
    let gate = Arc::new(Gate {
        reached: Arc::new(Notify::new()),
        open: Arc::new(Notify::new()),
    });
    let session = Setup::new(vec![
        tool_round(vec![call(
            "c1",
            "mcp__stub__search",
            serde_json::json!({"background": true}),
        )]),
        tool_round(vec![call("c1", "gate", serde_json::json!({}))]),
        text_round("done"),
    ])
    .tools(vec![Arc::clone(&gate) as Arc<dyn meka_tools::Tool>])
    .with_background()
    .connected_to(&stub)
    .asking(SHOWS_ELICITATIONS)
    .open()
    .await;
    let (mut events, _) = attach(&session.handle, showing_elicitations()).await;
    within(session.handle.start(says("search")))
        .await
        .expect("admitted");
    let mut seen = seen_until(&mut events, |event| {
        matches!(event, Event::Prompt(PromptEvent::Opened(_)))
    })
    .await;
    let Some(Event::Prompt(PromptEvent::Opened(prompt))) = seen.last().map(|event| &**event) else {
        panic!("the run's question opened: {seen:?}");
    };
    assert_eq!(prompt.turn_id, None, "the run's, not the turn's");
    within(gate.reached.notified()).await;
    within(session.handle.answer(events.id(), prompt.id, accepted()))
        .await
        .expect("answered");
    assert!(
        meka_mcp::testing::eventually(Duration::from_secs(20), async || {
            logs.logged().matches("search progress: ").count() >= 2
        })
        .await,
        "the progress of both the run's requests was handled: {}",
        logs.logged()
    );
    gate.open.notify_one();
    let (rest, _) = until_ended(&mut events).await;
    seen.extend(rest);
    assert!(
        !seen.iter().any(|event| matches!(
            &**event,
            Event::Part(PartEvent::Delta {
                delta: PartDelta::Progress { .. },
                ..
            })
        )),
        "no progress shown: {seen:?}"
    );
}

/// A connected server's form elicitation opens the session's prompt, naming the server, its
/// question and the turn whose call asks; the answer given reaches the server.
#[tokio::test]
async fn a_connected_mcp_server_s_form_elicitation_opens_the_sessions_prompt() {
    let stub = asking_stub(false).await;
    let session = Setup::new(vec![
        tool_round(vec![call("c1", "mcp__stub__search", serde_json::json!({}))]),
        text_round("done"),
    ])
    .connected_to(&stub)
    .asking(SHOWS_ELICITATIONS)
    .open()
    .await;
    let (mut events, _) = attach(&session.handle, showing_elicitations()).await;
    let turn = within(session.handle.start(says("search")))
        .await
        .expect("admitted")
        .turn_id;
    let seen = seen_until(&mut events, |event| {
        matches!(
            event,
            Event::Prompt(PromptEvent::Opened(_)) | Event::Turn(TurnEvent::Ended(_))
        )
    })
    .await;
    let Some(Event::Prompt(PromptEvent::Opened(prompt))) = seen.last().map(|event| &**event) else {
        panic!("the server's question opened a prompt: {seen:?}");
    };
    assert_eq!(prompt.turn_id, Some(turn));
    assert_eq!(Some(prompt.asked_by), session.row);
    assert!(
        matches!(&prompt.kind, crate::event::PromptKind::Elicitation {
            server,
            message,
            kind: meka_base::ports::ElicitationKind::Form { .. },
        } if server == "stub" && message == "Name?"),
        "{:?}",
        prompt.kind
    );
    within(session.handle.answer(events.id(), prompt.id, accepted()))
        .await
        .expect("answered");
    let (_, ended) = until_ended(&mut events).await;
    assert_eq!(ended.ending.status, TurnStatus::Succeeded);
    let answered: Vec<serde_json::Value> = stub
        .requests()
        .into_iter()
        .filter(|(method, params)| method == "tools/call" && params.get("inputResponses").is_some())
        .map(|(_, params)| params["inputResponses"]["answer"].clone())
        .collect();
    assert_eq!(answered, vec![
        serde_json::json!({"action": "accept", "content": {"name": "Ada"}})
    ]);
}
