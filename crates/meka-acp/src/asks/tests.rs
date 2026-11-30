//! The relay and the files against a scripted editor: the SDK's own connection between an agent
//! and a client in this process, the client handing each request it is sent to the test, which
//! answers it or does not, and a real runtime behind the agent.

use std::sync::Arc;

use agent_client_protocol::{
    Agent, Client,
    v1::{
        ConnectionTo, Responder,
        schema::{
            CreateElicitationRequest, CreateElicitationResponse, ElicitationAcceptAction,
            ElicitationAction, ReadTextFileResponse, RequestPermissionOutcome,
            RequestPermissionResponse, SelectedPermissionOutcome, SessionId, SessionNotification,
            SessionUpdate, WriteTextFileResponse,
        },
    },
};
use meka_agent::testing::{call, tool_round};
use meka_base::{error::Result, permission::Permission};
use meka_provider::mock::text_round;
use meka_runtime::{
    event::{Event, Row},
    history::HistoryEdge,
    observer::Observer,
    process::Runtime,
};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

use super::{
    super::{
        Latch, Wire, host_stop,
        tests::{Fixture, Reader, editor, lines, says, within},
        updates::{HostStop, Said},
    },
    *,
};
use crate::client::SharedClientState;

/// A request the editor was sent, held until the test answers it.
type Held<Q, A> = (Q, Responder<A>);

/// What the scripted editor was sent, as it was sent.
struct Editor {
    updates: UnboundedReceiver<SessionUpdate>,
    permissions: UnboundedReceiver<Held<RequestPermissionRequest, RequestPermissionResponse>>,
    reads: UnboundedReceiver<Held<ReadTextFileRequest, ReadTextFileResponse>>,
    writes: UnboundedReceiver<Held<WriteTextFileRequest, WriteTextFileResponse>>,
    elicitations: UnboundedReceiver<Held<CreateElicitationRequest, CreateElicitationResponse>>,
}

fn holding<Q, A: agent_client_protocol::JsonRpcResponse>(
    sender: &UnboundedSender<Held<Q, A>>,
    request: Q,
    responder: Responder<A>,
) -> std::result::Result<(), agent_client_protocol::Error> {
    sender
        .send((request, responder))
        .map_err(|_| agent_client_protocol::Error::internal_error())
}

/// A test's body with its type erased, as [`with_any_editor`] takes it.
type Body<'a> = Box<
    dyn FnOnce(ConnectionTo<Client>, Editor) -> std::pin::Pin<Box<dyn Future<Output = ()> + 'a>>
        + 'a,
>;

/// Run `body` as the agent's side of a connection to a scripted editor, handed the connection
/// and what the editor is sent.
async fn with_editor<'a>(body: impl AsyncFnOnce(ConnectionTo<Client>, Editor) + 'a) {
    let body: Body<'a> =
        Box::new(move |connection, editor| Box::pin(async move { body(connection, editor).await }));
    with_any_editor(body).await;
}

/// [`with_editor`] past the body's type. The connection is made here, in a function that is not
/// generic over the body, so its type is instantiated once and not once for every test: the session
/// tests' `with_any_editor` says what that costs.
async fn with_any_editor(body: Body<'_>) {
    let (update, updates) = unbounded_channel();
    let (permission, permissions) = unbounded_channel();
    let (read, reads) = unbounded_channel();
    let (write, writes) = unbounded_channel();
    let (elicitation, elicitations) = unbounded_channel();
    let client = Client
        .v1()
        .on_receive_notification(
            async move |notification: SessionNotification, _: ConnectionTo<Agent>| {
                update
                    .send(notification.update)
                    .map_err(|_| agent_client_protocol::Error::internal_error())
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .on_receive_request(
            async move |request: RequestPermissionRequest, responder, _: ConnectionTo<Agent>| {
                holding(&permission, request, responder)
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: ReadTextFileRequest, responder, _: ConnectionTo<Agent>| {
                holding(&read, request, responder)
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: WriteTextFileRequest, responder, _: ConnectionTo<Agent>| {
                holding(&write, request, responder)
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: CreateElicitationRequest, responder, _: ConnectionTo<Agent>| {
                holding(&elicitation, request, responder)
            },
            agent_client_protocol::on_receive_request!(),
        );
    let editor = Editor {
        updates,
        permissions,
        reads,
        writes,
        elicitations,
    };
    Agent
        .v1()
        .connect_with(client, async move |connection| {
            body(connection, editor).await;
            Ok(())
        })
        .await
        .expect("the connection runs to the test's end");
}

/// A session's reader as [`super::super::sessions`] builds one, in miniature: every update sent,
/// every prompt put to the editor and every closed one ended, and what the relay asks of it done.
struct Driven {
    reader: Reader,
    relay: Relay,
    told: tokio::sync::mpsc::UnboundedReceiver<Relayed>,
    wire: Wire,
    session: SessionHandle,
    /// What the latch's first trip asks to stop.
    runtime: Option<Runtime>,
    /// What the relay asked of the reader, in order.
    relayed: Vec<Relayed>,
    /// The events read, in order.
    events: Vec<Arc<Event>>,
}

impl Driven {
    async fn attach(
        connection: &ConnectionTo<Client>,
        session: &SessionHandle,
        observer: Observer,
        client: SharedClientState,
    ) -> Self {
        Self::attach_with(connection, connection, session, observer, client).await
    }

    /// A reader whose prompts go out on `asking`, beside updates on `connection`, one latch for
    /// both.
    async fn attach_with(
        connection: &ConnectionTo<Client>,
        asking: &ConnectionTo<Client>,
        session: &SessionHandle,
        observer: Observer,
        client: SharedClientState,
    ) -> Self {
        let session_id = SessionId::new(session.id().expect("its row").to_string());
        let wire = Wire {
            connection: connection.clone(),
            session_id: session_id.clone(),
            latch: Latch::default(),
        };
        let reader = Reader::attach(session, observer, client.clone()).await;
        let (relay, told) = Relay::new(
            Wire {
                connection: asking.clone(),
                session_id,
                latch: wire.latch.clone(),
            },
            client,
            session.clone(),
            reader.subscription.id(),
        );
        Self {
            reader,
            relay,
            told,
            wire,
            session: session.clone(),
            runtime: None,
            relayed: Vec::new(),
            events: Vec::new(),
        }
    }

    /// The connection was found gone: what the first to find it asks.
    fn tripped(&self) {
        if let Some(runtime) = &self.runtime {
            drop(runtime.stop_for_leaving());
        }
    }

    /// Take the next event, or the next thing the relay asks, and do what it says.
    async fn step(&mut self) {
        tokio::select! {
            biased;
            Some(relayed) = self.told.recv() => {
                self.relayed.push(relayed);
                match relayed {
                    Relayed::Cancelled { turn } => drop(host_stop(
                        &mut self.reader.updates,
                        &self.session,
                        Some(turn),
                        HostStop::new(),
                    )),
                    Relayed::Tripped => self.tripped(),
                }
            }
            published = within(self.reader.subscription.next()) => {
                let published = published.expect("the session goes on");
                let said = self.reader.updates.take(&published.event);
                for said in &said {
                    match said {
                        Said::Update(update) => {
                            if self.wire.send(SessionUpdate::clone(update)) == Sent::Tripped {
                                self.tripped();
                            }
                        }
                        Said::Ask(ask) => self.relay.ask(super::super::updates::Ask::clone(ask)),
                        Said::Closed { prompt, expired } => self.relay.closed(*prompt, *expired),
                        Said::Options(_) | Said::Ended(_) => {}
                    }
                }
                self.reader.said.extend(said);
                self.events.push(published.event);
            }
        }
    }

    /// Read until a turn's end has been drawn.
    async fn until_ended(&mut self) {
        let from = self.reader.said.len();
        while !self.reader.said[from..]
            .iter()
            .any(|said| matches!(said, Said::Ended(_)))
        {
            self.step().await;
        }
    }

    /// The answer the last turn's end gives, as a line.
    fn ended(&self) -> String {
        lines(&self.reader.said)
            .into_iter()
            .rev()
            .find(|line| line.starts_with("ended"))
            .expect("a turn ended")
    }
}

/// A tool above `read`, which a session at `read` with approvals on asks to run.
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

/// A tool that puts an MCP server's elicitation of `kind` and returns what was answered.
struct Elicit {
    url: bool,
    /// The form's schema.
    schema: serde_json::Value,
}

/// A form of one name to fill.
fn a_name() -> serde_json::Value {
    serde_json::json!({
        "type": "object",
        "properties": {"name": {"type": "string"}},
    })
}

#[async_trait::async_trait]
impl meka_tools::Tool for Elicit {
    fn definition(&self) -> meka_provider::ToolDefinition {
        meka_provider::ToolDefinition {
            name: "elicit".to_string(),
            description: "Elicit.".to_string(),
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
        let kind = if self.url {
            meka_base::ports::ElicitationKind::Url {
                url: "https://example.com/login".to_string(),
            }
        } else {
            meka_base::ports::ElicitationKind::Form {
                schema: self.schema.clone(),
            }
        };
        let answered = context
            .asks
            .elicit(meka_base::ports::ElicitationPrompt {
                server_name: "docs".to_string(),
                kind,
                message: "Which name?".to_string(),
                deadline: tokio::time::Instant::now() + std::time::Duration::from_secs(60),
                subagent_id: None,
            })
            .await;
        Ok(meka_tools::ToolOutput::text(format!("{answered:?}"), false))
    }
}

fn picked(option: &str) -> RequestPermissionResponse {
    RequestPermissionResponse::new(RequestPermissionOutcome::Selected(
        SelectedPermissionOutcome::new(option.to_string()),
    ))
}

/// The text the result of the call `id` holds in the session's history.
async fn result_of(fixture: &Fixture, session: &SessionHandle, id: &str) -> String {
    let page = within(fixture.runtime.catalog().history(
        session.id().expect("its row"),
        HistoryEdge::Before(None),
        100,
    ))
    .await
    .expect("the history reads");
    page.entries
        .iter()
        .find_map(|recorded| {
            let Row::Message { body, .. } = &recorded.row else {
                return None;
            };
            body.content.iter().find_map(|block| match block {
                meka_base::conversation::ContentBlock::ToolResult {
                    tool_use_id,
                    content,
                    ..
                } if tool_use_id == id => Some(
                    content
                        .iter()
                        .filter_map(|part| match part {
                            meka_base::conversation::ToolResultContent::Text { text } => {
                                Some(text.as_str())
                            }
                            _ => None,
                        })
                        .collect::<String>(),
                ),
                _ => None,
            })
        })
        .expect("the call's result")
}

/// A session at `read`, approvals on, whose turn calls `deploy` as `d1` and then `d2`.
async fn deploying(fixture: &Fixture) -> SessionHandle {
    fixture
        .session(Permission::Read, vec![
            tool_round(vec![call("d1", "deploy", serde_json::json!({}))]),
            tool_round(vec![call("d2", "deploy", serde_json::json!({}))]),
            text_round("Deployed."),
        ])
        .await
}

/// An approval is asked on the card the call opened, its options naming the tool; allowed once,
/// the call runs and the next is asked again; allowed for the session, the next is not asked and
/// runs; denied for the session, the next is not asked and is denied.
#[tokio::test(start_paused = true)]
async fn an_approval_allowed_once_asks_again_and_one_allowed_for_the_session_does_not() {
    let fixture = Fixture::new(vec![Arc::new(Deploy) as Arc<dyn meka_tools::Tool>]).await;
    for (first, asked, deployed) in [
        ("allow_once", 2, true),
        ("allow_always", 1, true),
        ("reject_always", 1, false),
    ] {
        let session = deploying(&fixture).await;
        with_editor(async |connection, mut sent| {
            let mut driven = Driven::attach(
                &connection,
                &session,
                editor(),
                SharedClientState::default(),
            )
            .await;
            within(session.start(says("deploy")))
                .await
                .expect("admitted");
            let answering = async {
                let mut seen = 0;
                while let Some((request, responder)) = sent.permissions.recv().await {
                    seen += 1;
                    if seen == 1 {
                        assert_eq!(request.tool_call.tool_call_id.0.as_ref(), "d1");
                        let labels: Vec<&str> = request
                            .options
                            .iter()
                            .map(|option| option.name.as_str())
                            .collect();
                        assert_eq!(labels, [
                            "Allow",
                            "Always allow any deploy",
                            "Deny",
                            "Always deny any deploy"
                        ]);
                        responder.respond(picked(first)).expect("answered");
                    } else {
                        responder.respond(picked("allow_once")).expect("answered");
                    }
                    if seen == asked {
                        return seen;
                    }
                }
                seen
            };
            let (_, seen) = within(async { tokio::join!(driven.until_ended(), answering) }).await;
            assert_eq!(seen, asked);
            assert_eq!(driven.ended(), "ended end_turn");
            assert_eq!(
                result_of(&fixture, &session, "d2").await == "deployed",
                deployed,
                "{first}"
            );
            assert!(
                sent.permissions.try_recv().is_err(),
                "{first}: nothing more was asked"
            );
        })
        .await;
    }
}

/// An approval denied fails its call, and the turn goes on, as
/// `acp_permission_reject_once_fails_tool_but_completes_turn` holds against the binary.
#[tokio::test(start_paused = true)]
async fn an_approval_denied_fails_its_call() {
    let fixture = Fixture::new(vec![Arc::new(Deploy) as Arc<dyn meka_tools::Tool>]).await;
    let session = deploying(&fixture).await;
    with_editor(async |connection, mut sent| {
        let mut driven = Driven::attach(
            &connection,
            &session,
            editor(),
            SharedClientState::default(),
        )
        .await;
        within(session.start(says("deploy")))
            .await
            .expect("admitted");
        let answering = async {
            for _ in 0..2 {
                let (_, responder) = sent.permissions.recv().await.expect("asked");
                responder.respond(picked("reject_once")).expect("answered");
            }
        };
        within(async { tokio::join!(driven.until_ended(), answering) }).await;
        assert_eq!(driven.ended(), "ended end_turn");
        assert_ne!(result_of(&fixture, &session, "d1").await, "deployed");
    })
    .await;
}

/// An editor that answers an approval with a JSON-RPC error, or with a result that does not parse,
/// denies that one call: the turn goes on, and nothing takes the editor for gone, since it is
/// still connected.
#[tokio::test(start_paused = true)]
async fn an_editor_s_failed_answer_to_an_approval_denies_its_call_and_the_turn_goes_on() {
    let fixture = Fixture::new(vec![Arc::new(Deploy) as Arc<dyn meka_tools::Tool>]).await;
    let session = deploying(&fixture).await;
    with_editor(async |connection, mut sent| {
        let mut driven = Driven::attach(
            &connection,
            &session,
            editor(),
            SharedClientState::default(),
        )
        .await;
        driven.runtime = Some(fixture.runtime.clone());
        within(session.start(says("deploy")))
            .await
            .expect("admitted");
        // Answered for as long as the turn runs: the first with an error, every later one with an
        // outcome this protocol does not define.
        let answering = async {
            let (_, responder) = sent.permissions.recv().await.expect("asked");
            responder
                .respond_with_error(agent_client_protocol::Error::internal_error())
                .expect("answered");
            while let Some((_, responder)) = sent.permissions.recv().await {
                responder
                    .erase_to_json()
                    .respond(serde_json::json!({"outcome": {"outcome": "a_newer_outcome"}}))
                    .expect("answered");
            }
        };
        within(async {
            tokio::select! {
                () = driven.until_ended() => {}
                () = answering => {}
            }
        })
        .await;
        assert_eq!(driven.ended(), "ended end_turn");
        assert!(driven.relayed.is_empty(), "{:?}", driven.relayed);
        assert!(!driven.wire.latch.is_tripped());
        assert_ne!(result_of(&fixture, &session, "d1").await, "deployed");
        assert_ne!(result_of(&fixture, &session, "d2").await, "deployed");
    })
    .await;
}

/// An approval the editor never answers expires: the request ends, and the call is denied.
#[tokio::test(start_paused = true)]
async fn an_approval_nobody_answers_expires_and_its_call_is_denied() {
    let fixture = Fixture::new(vec![Arc::new(Deploy) as Arc<dyn meka_tools::Tool>]).await;
    let session = deploying(&fixture).await;
    with_editor(async |connection, mut sent| {
        let mut driven = Driven::attach(
            &connection,
            &session,
            editor(),
            SharedClientState::default(),
        )
        .await;
        within(session.start(says("deploy")))
            .await
            .expect("admitted");
        let held = async {
            let mut held = Vec::new();
            for _ in 0..2 {
                held.push(sent.permissions.recv().await.expect("asked"));
            }
            held
        };
        // Two prompts that each wait out the approval's limit: longer than one wait's bound.
        let (_, held) = tokio::time::timeout(std::time::Duration::from_secs(4 * 3600), async {
            tokio::join!(driven.until_ended(), held)
        })
        .await
        .expect("the turn does not wait forever");
        assert_eq!(held.len(), 2);
        assert!(
            lines(&driven.reader.said)
                .iter()
                .any(|line| line == "closed expired=true")
        );
        assert_ne!(result_of(&fixture, &session, "d1").await, "deployed");
        // The request ended with its prompt: the editor's late answer reaches nobody.
        let (_, late) = held.into_iter().next().expect("the first request");
        late.respond(RequestPermissionResponse::new(
            RequestPermissionOutcome::Cancelled,
        ))
        .expect("answered");
        let told =
            tokio::time::timeout(std::time::Duration::from_secs(1), driven.told.recv()).await;
        assert!(told.is_err(), "{told:?}");
    })
    .await;
}

/// A stop while the editor holds an approval closes the prompt and ends the turn as cancelled, as
/// `acp_session_request_permission_canceled_by_session_cancel` holds against the binary; so does
/// the editor answering it `cancelled` with no cancel sent, which says the turn is cancelled.
#[tokio::test(start_paused = true)]
async fn a_stop_or_an_approval_answered_cancelled_ends_the_turn_as_cancelled() {
    let fixture = Fixture::new(vec![Arc::new(Deploy) as Arc<dyn meka_tools::Tool>]).await;
    for answered_cancelled in [false, true] {
        let session = deploying(&fixture).await;
        with_editor(async |connection, mut sent| {
            let mut driven = Driven::attach(
                &connection,
                &session,
                editor(),
                SharedClientState::default(),
            )
            .await;
            within(session.start(says("deploy")))
                .await
                .expect("admitted");
            let (_, responder) = within(async {
                loop {
                    tokio::select! {
                        held = sent.permissions.recv() => break held.expect("asked"),
                        () = driven.step() => {}
                    }
                }
            })
            .await;
            if answered_cancelled {
                responder
                    .respond(RequestPermissionResponse::new(
                        RequestPermissionOutcome::Cancelled,
                    ))
                    .expect("answered");
            } else {
                drop(host_stop(
                    &mut driven.reader.updates,
                    &session,
                    None,
                    HostStop::new(),
                ));
            }
            driven.until_ended().await;
            assert_eq!(driven.ended(), "ended cancelled");
            assert!(
                lines(&driven.reader.said)
                    .iter()
                    .any(|line| line == "closed expired=false")
            );
            assert_eq!(
                matches!(driven.relayed.as_slice(), [Relayed::Cancelled { .. }]),
                answered_cancelled,
                "{:?}",
                driven.relayed
            );
        })
        .await;
    }
}

/// An elicitation the editor can show is put to it and answered with what it said; one it cannot
/// is declined without asking, in the words the editor has always been given.
#[tokio::test(start_paused = true)]
async fn an_elicitation_shown_is_answered_and_one_the_editor_cannot_show_is_declined() {
    for url in [false, true] {
        let fixture = Fixture::new(vec![Arc::new(Elicit {
            url,
            schema: a_name(),
        }) as Arc<dyn meka_tools::Tool>])
        .await;
        let session = fixture
            .session(Permission::Read, vec![
                tool_round(vec![call("e1", "elicit", serde_json::json!({}))]),
                text_round("Thanks."),
            ])
            .await;
        with_editor(async |connection, mut sent| {
            let mut driven = Driven::attach(
                &connection,
                &session,
                editor(),
                SharedClientState::default(),
            )
            .await;
            within(session.start(says("ask me")))
                .await
                .expect("admitted");
            let answering = async {
                if url {
                    return;
                }
                let (request, responder) = sent.elicitations.recv().await.expect("asked");
                assert!(
                    request.message.contains("Which name?"),
                    "{}",
                    request.message
                );
                responder
                    .respond(CreateElicitationResponse::new(ElicitationAction::Accept(
                        ElicitationAcceptAction::new(),
                    )))
                    .expect("answered");
            };
            within(async { tokio::join!(driven.until_ended(), answering) }).await;
            let result = result_of(&fixture, &session, "e1").await;
            if url {
                assert!(result.contains("Decline"), "{result}");
                assert!(
                    lines(&driven.reader.said).iter().any(|line| line.contains(
                        "MCP elicitation from 'docs' declined: the client does not support url \
                         elicitation"
                    )),
                    "{:?}",
                    lines(&driven.reader.said)
                );
                assert!(sent.elicitations.try_recv().is_err(), "nothing was asked");
            } else {
                assert!(result.contains("Accept"), "{result}");
            }
        })
        .await;
    }
}

/// The capabilities of an editor that serves both `fs/*` methods.
fn serving_files() -> agent_client_protocol::v1::schema::ClientCapabilities {
    serde_json::from_value(serde_json::json!({
        "fs": {"readTextFile": true, "writeTextFile": true}
    }))
    .expect("capabilities")
}

/// A read the editor serves is the call's text, whatever the disk holds; a read it will not serve
/// (`RESOURCE_NOT_FOUND`) is the disk's; a write it serves never reaches the disk: as
/// `acp_fs_read_text_file_is_delegated_when_capability_offered` and
/// `acp_fs_write_text_file_is_delegated_when_capability_offered` hold against the binary.
#[tokio::test(start_paused = true)]
async fn reads_and_writes_go_to_the_editor_and_a_read_it_will_not_serve_to_the_disk() {
    let fixture = Fixture::new(Vec::new()).await;
    std::fs::write(fixture.work().join("disk.txt"), "from the disk\n").expect("a file");
    // The editor's buffer is what a read is served from, whatever the disk holds under it.
    std::fs::write(fixture.work().join("open.txt"), "on the disk\n").expect("a file");
    let session = fixture
        .session(Permission::Workspace, vec![
            tool_round(vec![call(
                "r1",
                "file_read",
                serde_json::json!({"path": "open.txt"}),
            )]),
            tool_round(vec![call(
                "r2",
                "file_read",
                serde_json::json!({"path": "disk.txt"}),
            )]),
            tool_round(vec![call(
                "w1",
                "file_write",
                serde_json::json!({"path": "new.txt", "content": "written\n"}),
            )]),
            text_round("Done."),
        ])
        .await;
    with_editor(async |connection, mut sent| {
        let wire = Wire {
            connection: connection.clone(),
            session_id: SessionId::new(session.id().expect("its row").to_string()),
            latch: Latch::default(),
        };
        let files = EditorFiles::attached(wire, &serving_files(), true);
        assert!(files.as_ref().is_some_and(|files| files.writes()));
        let observer = Observer { files, ..editor() };
        let mut driven = Driven::attach(
            &connection,
            &session,
            observer,
            SharedClientState::default(),
        )
        .await;
        within(session.start(says("edit"))).await.expect("admitted");
        let serving = async {
            let (request, responder) = sent.reads.recv().await.expect("a read");
            assert!(request.path.ends_with("open.txt"), "{request:?}");
            responder
                .respond(ReadTextFileResponse::new("from the editor\n".to_string()))
                .expect("answered");
            let (request, responder) = sent.reads.recv().await.expect("a read");
            assert!(request.path.ends_with("disk.txt"), "{request:?}");
            responder
                .respond_with_error(agent_client_protocol::Error::new(
                    agent_client_protocol::ErrorCode::RESOURCE_NOT_FOUND,
                    "not open",
                ))
                .expect("answered");
            // A write reads what it replaces first, from where the write will go.
            let (request, responder) = sent.reads.recv().await.expect("a read");
            assert!(request.path.ends_with("new.txt"), "{request:?}");
            responder
                .respond(ReadTextFileResponse::new(String::new()))
                .expect("answered");
            let (request, responder) = sent.writes.recv().await.expect("a write");
            assert!(request.path.ends_with("new.txt"), "{request:?}");
            assert_eq!(request.content, "written\n");
            responder
                .respond(WriteTextFileResponse::new())
                .expect("answered");
        };
        within(async { tokio::join!(driven.until_ended(), serving) }).await;
        assert!(
            result_of(&fixture, &session, "r1")
                .await
                .contains("from the editor")
        );
        assert!(
            result_of(&fixture, &session, "r2")
                .await
                .contains("from the disk")
        );
        assert!(
            !fixture.work().join("new.txt").exists(),
            "the editor's write never reaches the disk"
        );
    })
    .await;
}

/// A read stopped while the editor holds it is abandoned with the turn, and its call says it was
/// interrupted, as a close during an unanswered read has it.
#[tokio::test(start_paused = true)]
async fn a_read_stopped_mid_request_is_recorded_as_interrupted() {
    let fixture = Fixture::new(Vec::new()).await;
    let session = fixture
        .session(Permission::Read, vec![
            tool_round(vec![call(
                "r1",
                "file_read",
                serde_json::json!({"path": "open.txt"}),
            )]),
            text_round("Never."),
        ])
        .await;
    std::fs::write(fixture.work().join("open.txt"), "on the disk\n").expect("a file");
    with_editor(async |connection, mut sent| {
        let wire = Wire {
            connection: connection.clone(),
            session_id: SessionId::new(session.id().expect("its row").to_string()),
            latch: Latch::default(),
        };
        let observer = Observer {
            files: EditorFiles::attached(wire, &serving_files(), true),
            ..editor()
        };
        let mut driven = Driven::attach(
            &connection,
            &session,
            observer,
            SharedClientState::default(),
        )
        .await;
        within(session.start(says("read"))).await.expect("admitted");
        let _held = within(sent.reads.recv()).await.expect("a read");
        drop(host_stop(
            &mut driven.reader.updates,
            &session,
            None,
            HostStop::new(),
        ));
        driven.until_ended().await;
        assert_eq!(driven.ended(), "ended cancelled");
        assert_eq!(
            result_of(&fixture, &session, "r1").await,
            "Tool error: the call was interrupted"
        );
    })
    .await;
}

/// A write stopped while the editor holds it is abandoned with the turn, as a read is: its call
/// says it was interrupted, and nothing reaches the disk.
#[tokio::test(start_paused = true)]
async fn a_write_stopped_mid_request_is_recorded_as_interrupted() {
    let fixture = Fixture::new(Vec::new()).await;
    let session = fixture
        .session(Permission::Workspace, vec![
            tool_round(vec![call(
                "w1",
                "file_write",
                serde_json::json!({"path": "new.txt", "content": "written\n"}),
            )]),
            text_round("Never."),
        ])
        .await;
    with_editor(async |connection, mut sent| {
        let wire = Wire {
            connection: connection.clone(),
            session_id: SessionId::new(session.id().expect("its row").to_string()),
            latch: Latch::default(),
        };
        let observer = Observer {
            files: EditorFiles::attached(wire, &serving_files(), true),
            ..editor()
        };
        let mut driven = Driven::attach(
            &connection,
            &session,
            observer,
            SharedClientState::default(),
        )
        .await;
        within(session.start(says("write")))
            .await
            .expect("admitted");
        // A write reads what it replaces first, from where the write will go.
        let (request, responder) = within(sent.reads.recv()).await.expect("a read");
        assert!(request.path.ends_with("new.txt"), "{request:?}");
        responder
            .respond(ReadTextFileResponse::new(String::new()))
            .expect("answered");
        let _held = within(sent.writes.recv()).await.expect("a write");
        drop(host_stop(
            &mut driven.reader.updates,
            &session,
            None,
            HostStop::new(),
        ));
        driven.until_ended().await;
        assert_eq!(driven.ended(), "ended cancelled");
        assert_eq!(
            result_of(&fixture, &session, "w1").await,
            "Tool error: the call was interrupted"
        );
        assert!(
            !fixture.work().join("new.txt").exists(),
            "a stopped write never reaches the disk"
        );
    })
    .await;
}

/// An editor that serves no reads, or a host that keeps the files, attaches no service: a write
/// follows its read; one that serves reads and no writes leaves its writes to the disk.
#[tokio::test(start_paused = true)]
async fn the_file_service_is_attached_as_the_editor_and_the_configuration_say() {
    with_editor(async |connection, _sent| {
        let wire = || Wire {
            connection: connection.clone(),
            session_id: SessionId::new("s".to_string()),
            latch: Latch::default(),
        };
        assert!(EditorFiles::attached(wire(), &serving_files(), false).is_none());
        assert!(EditorFiles::attached(wire(), &Default::default(), true).is_none());
        let fs =
            |read: bool, write: bool| -> agent_client_protocol::v1::schema::ClientCapabilities {
                serde_json::from_value(serde_json::json!({
                    "fs": {"readTextFile": read, "writeTextFile": write}
                }))
                .expect("capabilities")
            };
        assert!(EditorFiles::attached(wire(), &fs(false, true), true).is_none());
        let reads_only = EditorFiles::attached(wire(), &fs(true, false), true).expect("attached");
        assert!(!reads_only.writes());
    })
    .await;
}

/// A send the connection refuses trips the latch once: the first send to find the connection gone
/// is told so, the one that asks the runtime to stop for leaving, and each after it that the
/// connection was gone already.
#[tokio::test(start_paused = true)]
async fn a_send_that_fails_trips_the_latch_once() {
    let mut kept = None;
    with_editor(async |connection, _sent| kept = Some(connection.clone())).await;
    let wire = Wire {
        connection: kept.expect("the connection"),
        session_id: SessionId::new("s".to_string()),
        latch: Latch::default(),
    };
    let update = || SessionUpdate::Plan(agent_client_protocol::v1::schema::Plan::new(Vec::new()));
    assert_eq!(wire.send(update()), Sent::Tripped);
    assert_eq!(wire.send(update()), Sent::Lost);
    assert!(wire.latch.is_tripped());
}

/// A tool that asks to be approved with no call the editor was shown, as a sub-agent's question
/// reaches its root: the host opens a card of its own for it.
struct AskFirst;

#[async_trait::async_trait]
impl meka_tools::Tool for AskFirst {
    fn definition(&self) -> meka_provider::ToolDefinition {
        meka_provider::ToolDefinition {
            name: "ask_first".to_string(),
            description: "Ask first.".to_string(),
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
        let outcome = context
            .asks
            .approve(meka_base::ports::PermissionRequest {
                tool_name: "build".to_string(),
                primary_param: None,
                input: serde_json::json!({}),
                cancellation: context.cancellation.clone(),
                tool_call: None,
            })
            .await;
        Ok(meka_tools::ToolOutput::text(format!("{outcome:?}"), false))
    }
}

/// A stop the host makes while the editor holds an approval on a card of the host's own leaves
/// that card to the editor, which marks every call unfinished at a cancel.
#[tokio::test(start_paused = true)]
async fn the_host_s_stop_leaves_the_card_of_an_approval_it_asked_to_the_editor() {
    let fixture = Fixture::new(vec![Arc::new(AskFirst) as Arc<dyn meka_tools::Tool>]).await;
    let session = fixture
        .session(Permission::Read, vec![
            tool_round(vec![call("a1", "ask_first", serde_json::json!({}))]),
            text_round("Never."),
        ])
        .await;
    with_editor(async |connection, mut sent| {
        let mut driven = Driven::attach(
            &connection,
            &session,
            editor(),
            SharedClientState::default(),
        )
        .await;
        within(session.start(says("ask"))).await.expect("admitted");
        let (request, _held) = within(async {
            loop {
                tokio::select! {
                    held = sent.permissions.recv() => break held.expect("asked"),
                    () = driven.step() => {}
                }
            }
        })
        .await;
        let card = request.tool_call.tool_call_id.0.to_string();
        assert!(card.starts_with("permission-"), "{card}");
        drop(host_stop(
            &mut driven.reader.updates,
            &session,
            None,
            HostStop::new(),
        ));
        driven.until_ended().await;
        assert_eq!(driven.ended(), "ended cancelled");
        let told: Vec<String> = lines(&driven.reader.said)
            .into_iter()
            .filter(|line| line.contains(&card))
            .collect();
        assert_eq!(
            told.len(),
            2,
            "the card and its ask, and no close: {told:?}"
        );
    })
    .await;
}

/// The editor answering `cancelled` a question a background run asked, which no turn asked, is
/// a denial: the run goes on at once, and the turn running beside it is not stopped.
#[tokio::test(start_paused = true)]
async fn a_background_run_s_approval_answered_cancelled_is_denied_and_stops_no_turn() {
    let fixture = Fixture::new(vec![Arc::new(meka_tools::DetachableForTest(
        Arc::new(AskFirst) as Arc<dyn meka_tools::Tool>
    )) as Arc<dyn meka_tools::Tool>])
    .await;
    let gate = tokio_util::sync::CancellationToken::new();
    let session = fixture
        .session(Permission::Read, vec![
            tool_round(vec![call(
                "a1",
                "ask_first",
                serde_json::json!({"background": true}),
            )]),
            vec![
                meka_provider::mock::MockEvent::Text {
                    text: "Waiting.".to_string(),
                },
                meka_provider::mock::MockEvent::Hold { gate: gate.clone() },
                meka_provider::mock::MockEvent::MessageEnd {
                    stop_reason: meka_provider::mock::MockStopReason::EndTurn,
                },
            ],
        ])
        .await;
    with_editor(async |connection, mut sent| {
        let mut driven = Driven::attach(
            &connection,
            &session,
            editor(),
            SharedClientState::default(),
        )
        .await;
        within(session.start(says("ask in the background")))
            .await
            .expect("admitted");
        let (_, responder) = within(async {
            loop {
                tokio::select! {
                    held = sent.permissions.recv() => break held.expect("asked"),
                    () = driven.step() => {}
                }
            }
        })
        .await;
        responder
            .respond(RequestPermissionResponse::new(
                RequestPermissionOutcome::Cancelled,
            ))
            .expect("answered");
        // The run is answered and ends while the turn's round still holds.
        within(async {
            while !driven.events.iter().any(|event| {
                matches!(&**event, Event::Task(task)
                    if task.status == meka_base::task::TaskStatus::Completed)
            }) {
                driven.step().await;
            }
        })
        .await;
        gate.cancel();
        within(driven.until_ended()).await;
        assert_eq!(driven.ended(), "ended end_turn");
        assert!(driven.relayed.is_empty(), "{:?}", driven.relayed);
        let tasks = within(
            fixture
                .runtime
                .tasks()
                .list(meka_runtime::tree::TaskFilter {
                    session: session.id(),
                    status: None,
                }),
        )
        .await
        .expect("the tasks read");
        assert!(
            tasks[0]
                .outcome
                .as_deref()
                .is_some_and(|outcome| outcome.contains("Deny")),
            "{tasks:?}"
        );
    })
    .await;
}

/// A request the connection refuses answers the session nothing: the latch it trips asks the
/// runtime to stop for leaving, the stop closes the prompt, and no round runs after the refusal.
#[tokio::test(start_paused = true)]
async fn a_refused_request_answers_nothing_and_the_latch_s_stop_ends_the_turn() {
    let fixture = Fixture::new(vec![Arc::new(Deploy) as Arc<dyn meka_tools::Tool>]).await;
    let gate = tokio_util::sync::CancellationToken::new();
    let provider = fixture.scripts.give(vec![
        tool_round(vec![call("d1", "deploy", serde_json::json!({}))]),
        vec![meka_provider::mock::MockEvent::Hold { gate: gate.clone() }],
    ]);
    let session = fixture.create(Permission::Read).await;
    let mut gone = None;
    with_editor(async |connection, _sent| gone = Some(connection.clone())).await;
    let gone = gone.expect("a connection that has ended");
    with_editor(async |connection, _sent| {
        let mut driven = Driven::attach_with(
            &connection,
            &gone,
            &session,
            editor(),
            SharedClientState::default(),
        )
        .await;
        driven.runtime = Some(fixture.runtime.clone());
        within(session.start(says("deploy")))
            .await
            .expect("admitted");
        within(driven.until_ended()).await;
        assert_eq!(driven.ended(), "ended cancelled");
        assert_eq!(driven.relayed, [Relayed::Tripped]);
        assert_eq!(provider.streams().len(), 1, "no round after the refusal");
        // Closed by the stop, not by an answer the relay gave ahead of it.
        let closed: Vec<&meka_runtime::event::PromptOutcome> = driven
            .events
            .iter()
            .filter_map(|event| match &**event {
                Event::Prompt(meka_runtime::event::PromptEvent::Closed { outcome, .. }) => {
                    Some(outcome)
                }
                _ => None,
            })
            .collect();
        assert!(
            matches!(closed.as_slice(), [
                meka_runtime::event::PromptOutcome::Canceled
            ]),
            "{closed:?}"
        );
    })
    .await;
}

/// An editor's refusal of a read other than "not found" fails the call in the words it has always
/// failed in, and never falls back to the disk: the editor may hold unsaved text.
#[tokio::test(start_paused = true)]
async fn an_editor_s_failed_read_fails_the_call_and_never_reads_the_disk() {
    let fixture = Fixture::new(Vec::new()).await;
    std::fs::write(fixture.work().join("open.txt"), "on the disk\n").expect("a file");
    let session = fixture
        .session(Permission::Read, vec![
            tool_round(vec![call(
                "r1",
                "file_read",
                serde_json::json!({"path": "open.txt"}),
            )]),
            text_round("Failed."),
        ])
        .await;
    with_editor(async |connection, mut sent| {
        let wire = Wire {
            connection: connection.clone(),
            session_id: SessionId::new(session.id().expect("its row").to_string()),
            latch: Latch::default(),
        };
        let observer = Observer {
            files: EditorFiles::attached(wire, &serving_files(), true),
            ..editor()
        };
        let mut driven = Driven::attach(
            &connection,
            &session,
            observer,
            SharedClientState::default(),
        )
        .await;
        within(session.start(says("read"))).await.expect("admitted");
        let serving = async {
            let (_, responder) = sent.reads.recv().await.expect("a read");
            responder
                .respond_with_error(agent_client_protocol::Error::internal_error())
                .expect("answered");
        };
        within(async { tokio::join!(driven.until_ended(), serving) }).await;
        let result = result_of(&fixture, &session, "r1").await;
        assert!(result.contains("fs/read_text_file failed: "), "{result}");
        assert!(!result.contains("on the disk"), "{result}");
    })
    .await;
}

/// An elicitation whose form ACP cannot express is declined without asking, and one whose request
/// the editor fails is declined, each with the notice the editor has always been given.
#[tokio::test(start_paused = true)]
async fn an_elicitation_that_cannot_be_put_or_fails_is_declined_with_its_notice() {
    let nested = serde_json::json!({
        "type": "object",
        "properties": {"address": {"type": "object", "properties": {}}},
    });
    for (schema, notice) in [
        (nested, "its schema uses a field type ACP cannot express"),
        (a_name(), "elicitation/create failed: "),
    ] {
        let fixture = Fixture::new(vec![Arc::new(Elicit {
            url: false,
            schema: schema.clone(),
        }) as Arc<dyn meka_tools::Tool>])
        .await;
        let session = fixture
            .session(Permission::Read, vec![
                tool_round(vec![call("e1", "elicit", serde_json::json!({}))]),
                text_round("Thanks."),
            ])
            .await;
        with_editor(async |connection, mut sent| {
            let mut driven = Driven::attach(
                &connection,
                &session,
                editor(),
                SharedClientState::default(),
            )
            .await;
            within(session.start(says("ask me")))
                .await
                .expect("admitted");
            let failing = async {
                if schema == a_name() {
                    let (_, responder) = sent.elicitations.recv().await.expect("asked");
                    responder
                        .respond_with_error(agent_client_protocol::Error::internal_error())
                        .expect("answered");
                }
            };
            within(async { tokio::join!(driven.until_ended(), failing) }).await;
            assert!(
                result_of(&fixture, &session, "e1")
                    .await
                    .contains("Decline")
            );
            // Said by the relay on the wire, ahead of the answer that declines.
            let declined = format!("MCP elicitation from 'docs' declined: {notice}");
            within(async {
                while let Some(update) = sent.updates.recv().await {
                    if super::super::tests::update_line(&update).contains(&declined) {
                        return;
                    }
                }
                panic!("the editor was not told why");
            })
            .await;
        })
        .await;
    }
}
