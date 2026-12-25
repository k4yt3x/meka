//! The request layer over the SDK's connection between an editor and an agent in this process,
//! against scripted turns of a real runtime: a session let go for idleness is opened again by the
//! request that finds it so, whatever its reader is doing, and the requests sent behind an opening
//! are served in the order they were sent. Every wait a deadlock would make endless is bounded by
//! [`within`], whose timer a paused clock reaches only once nothing at all can run.

use std::{sync::Arc, time::Duration};

use agent_client_protocol::{
    Agent, Client,
    v1::{
        ConnectionTo,
        schema::{
            CancelNotification, ClientCapabilities, CloseSessionRequest, ContentBlock,
            DeleteSessionRequest, ForkSessionRequest, ImageContent, InitializeRequest,
            ListSessionsRequest, LoadSessionRequest, NewSessionRequest, PromptRequest,
            ResumeSessionRequest, SessionConfigValueId, SessionId, SessionNotification,
            SessionUpdate, SetSessionConfigOptionRequest, SetSessionModeRequest, StopReason,
            TextContent,
        },
    },
};
use meka_base::permission::Permission;
use meka_provider::mock::{MockEvent, MockStopReason, text_round};
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};
use uuid::Uuid;

use super::{
    super::tests::{Fixture, within},
    *,
};

/// What a host serves with in a test: nothing of the run's own, and no directory of Meka's own.
fn serving() -> Serving {
    Serving {
        vision: true,
        relay_provider_errors: false,
        client_filesystem: false,
        run_roots: Vec::new(),
        readable_roots: Vec::new(),
        directories: meka_base::paths::Directories::new(None, None),
    }
}

/// The editor's end of the connection, and what it was sent.
struct Editor {
    connection: ConnectionTo<Agent>,
    updates: UnboundedReceiver<SessionNotification>,
}

/// A test's body with its type erased, as [`with_any_editor`] takes it.
type Body<'a> = Box<dyn FnOnce(Editor) -> std::pin::Pin<Box<dyn Future<Output = ()> + 'a>> + 'a>;

/// Run `body` as an editor connected to `host`, initialized as one that advertised nothing.
async fn with_editor<'a>(host: Arc<Host>, body: impl AsyncFnOnce(Editor) + 'a) {
    let body: Body<'a> = Box::new(move |editor| Box::pin(async move { body(editor).await }));
    with_any_editor(host, body).await;
}

/// [`with_editor`] past the body's type. The connection is made here, in a function that is not
/// generic: made in one generic over the body, the type of the connection with the host's handlers
/// chained is instantiated again for every test, and its name, tens of kilobytes long and repeated
/// in every function over it, takes the tests' debug information to gigabytes. Building it then
/// needs about 16 GB of memory, and on Windows its PDB reaches the format's 4 GB.
async fn with_any_editor(host: Arc<Host>, body: Body<'_>) {
    let (agent_side, client_side) = agent_client_protocol::Channel::duplex();
    let (finish, finished) = tokio::sync::oneshot::channel::<()>();
    let (update, updates) = unbounded_channel();
    let served = super::super::requests::serve(host, agent_side, async move |_| {
        if finished.await.is_err() {
            tracing::debug!("the test ended before it said so");
        }
        Ok(())
    });
    let editor = Client
        .v1()
        .on_receive_notification(
            async move |notification: SessionNotification, _: ConnectionTo<Agent>| {
                update
                    .send(notification)
                    .map_err(|_| agent_client_protocol::Error::internal_error())
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .connect_with(client_side, async move |connection: ConnectionTo<Agent>| {
            connection
                .send_request(
                    InitializeRequest::new(agent_client_protocol::schema::ProtocolVersion::V1)
                        .client_capabilities(ClientCapabilities::default()),
                )
                .block_task()
                .await?;
            body(Editor {
                connection,
                updates,
            })
            .await;
            finish.send(()).expect("the host still serves");
            Ok(())
        });
    let (served, edited) = tokio::join!(served, editor);
    served.expect("the host serves to the test's end");
    edited.expect("the editor's connection runs to the test's end");
}

/// A prompt of `words` for `session`.
fn prompt(session: &SessionId, words: &str) -> PromptRequest {
    PromptRequest::new(session.clone(), vec![ContentBlock::Text(TextContent::new(
        words,
    ))])
}

/// The text of every reply chunk the editor has been sent so far.
fn replies(updates: &mut UnboundedReceiver<SessionNotification>) -> Vec<String> {
    let mut said = Vec::new();
    while let Ok(notification) = updates.try_recv() {
        if let SessionUpdate::AgentMessageChunk(chunk) = notification.update
            && let ContentBlock::Text(text) = chunk.content
        {
            said.push(text.text);
        }
    }
    said
}

/// A session the editor created and then closed, whose next opening runs `rounds`.
async fn closed_session(
    fixture: &Fixture,
    editor: &Editor,
    rounds: Vec<Vec<MockEvent>>,
) -> SessionId {
    // A session created takes the script given first, and one opened by its id the next.
    fixture.scripts.give(Vec::new());
    fixture.scripts.give(rounds);
    let created = within(
        editor
            .connection
            .send_request(NewSessionRequest::new(fixture.work()))
            .block_task(),
    )
    .await
    .expect("created");
    within(
        editor
            .connection
            .send_request(CloseSessionRequest::new(created.session_id.clone()))
            .block_task(),
    )
    .await
    .expect("closed");
    created.session_id
}

/// A session let go for idleness is opened again by the next request that names it: once its
/// reader has read that it closed, and when the request comes as the reader is about to, the
/// reader of the session opened again being the one that answers and staying in the table.
#[tokio::test(start_paused = true)]
async fn a_session_let_go_for_idleness_is_opened_again_by_the_request_that_finds_it() {
    let idle = Duration::from_secs(60);
    let fixture = Fixture::releasing(Vec::new(), Some(idle)).await;
    let host = Host::new(fixture.runtime.clone(), serving());
    fixture.scripts.give(Vec::new());
    fixture.scripts.give(vec![
        text_round("first answer"),
        text_round("second answer"),
        text_round("third answer"),
    ]);
    with_editor(Arc::clone(&host), async |mut editor| {
        let created = within(
            editor
                .connection
                .send_request(NewSessionRequest::new(fixture.work()))
                .block_task(),
        )
        .await
        .expect("created");
        let session = created.session_id;
        let id = Uuid::parse_str(session.0.as_ref()).expect("an id");
        let let_go = async || {
            tokio::time::advance(idle + Duration::from_secs(1)).await;
            within(async {
                while fixture.runtime.lookup(id).is_some() {
                    tokio::task::yield_now().await;
                }
            })
            .await;
        };

        // Once the reader has read that its session closed.
        let_go().await;
        let first = host.resident(id).expect("still open");
        within(first.ended()).await;
        let answered = within(
            editor
                .connection
                .send_request(prompt(&session, "again"))
                .block_task(),
        )
        .await
        .expect("answered");
        assert_eq!(answered.stop_reason, StopReason::EndTurn);
        assert!(
            replies(&mut editor.updates).contains(&"first answer".to_string()),
            "the session opened again ran the turn"
        );

        // As the reader is about to read it.
        let held = host.hold_at_closed_for_test();
        let_go().await;
        within(held.reached.notified()).await;
        let answered = within(
            editor
                .connection
                .send_request(prompt(&session, "and again"))
                .block_task(),
        )
        .await
        .expect("answered while the old reader waits");
        assert_eq!(answered.stop_reason, StopReason::EndTurn);
        host.stop_holding_for_test();
        held.go.notify_one();
        let (resident, _) = fixture.runtime.lookup(id).expect("opened again");
        let open = host.resident(id).expect("in the table");
        assert!(open.handle.is_same_session_as(&resident));
        // The old reader ended, and the one that answered is the session's still.
        let answered = within(
            editor
                .connection
                .send_request(prompt(&session, "once more"))
                .block_task(),
        )
        .await
        .expect("answered by the reader of the session opened again");
        assert_eq!(answered.stop_reason, StopReason::EndTurn);
        assert_eq!(
            replies(&mut editor.updates)
                .into_iter()
                .filter(|said| said.ends_with("answer"))
                .collect::<Vec<_>>(),
            ["second answer", "third answer"]
        );
    })
    .await;
}

/// A session let go for idleness is opened again by the next request in the directory its row
/// records, not the one the editor named when it first opened it: a move of the row made elsewhere
/// meanwhile stands.
#[tokio::test(start_paused = true)]
async fn a_session_opened_again_after_idleness_runs_in_the_directory_its_row_records() {
    let idle = Duration::from_secs(60);
    let fixture = Fixture::releasing(Vec::new(), Some(idle)).await;
    let host = Host::new(fixture.runtime.clone(), serving());
    fixture.scripts.give(Vec::new());
    fixture.scripts.give(vec![text_round("answer")]);
    let elsewhere = fixture.work().join("elsewhere");
    std::fs::create_dir_all(&elsewhere).expect("a second directory");
    let elsewhere = meka_base::workspace::canonical_for_test(&elsewhere);
    with_editor(Arc::clone(&host), async |editor| {
        let created = within(
            editor
                .connection
                .send_request(NewSessionRequest::new(fixture.work()))
                .block_task(),
        )
        .await
        .expect("created");
        let session = created.session_id;
        let id = Uuid::parse_str(session.0.as_ref()).expect("an id");
        tokio::time::advance(idle + Duration::from_secs(1)).await;
        within(async {
            while fixture.runtime.lookup(id).is_some() {
                tokio::task::yield_now().await;
            }
        })
        .await;
        // Another hand moves the stored row while nothing holds it.
        within(fixture.runtime.catalog().set(
            id,
            meka_runtime::handle::SettingChange::Directory(elsewhere.clone()),
        ))
        .await
        .expect("moved");
        let answered = within(
            editor
                .connection
                .send_request(prompt(&session, "again"))
                .block_task(),
        )
        .await
        .expect("answered");
        assert_eq!(answered.stop_reason, StopReason::EndTurn);
        let shown = within(fixture.runtime.catalog().show(id))
            .await
            .expect("shown");
        let recorded = shown.record.row.and_then(|row| row.cwd);
        assert_eq!(
            recorded.as_deref(),
            Some(elsewhere.as_path()),
            "opened again in the directory its row records"
        );
    })
    .await;
}

/// A delete of a session the editor has open is answered once the session's reader has taken its
/// end, so nothing is sent for it behind the answer, and the host has forgotten it by then.
#[tokio::test(start_paused = true)]
async fn a_delete_of_a_session_the_editor_has_open_is_answered_once_its_reader_has_ended() {
    let fixture = Fixture::new(Vec::new()).await;
    let host = Host::new(fixture.runtime.clone(), serving());
    fixture.scripts.give(Vec::new());
    with_editor(Arc::clone(&host), async |editor| {
        let created = within(
            editor
                .connection
                .send_request(NewSessionRequest::new(fixture.work()))
                .block_task(),
        )
        .await
        .expect("created");
        let id = Uuid::parse_str(created.session_id.0.as_ref()).expect("an id");
        let held = host.hold_at_closed_for_test();
        let mut deleting = std::pin::pin!(
            editor
                .connection
                .send_request(DeleteSessionRequest::new(created.session_id.clone()))
                .block_task()
        );
        within(held.reached.notified()).await;
        // The paused clock reaches the bound only once nothing else can run.
        assert!(
            tokio::time::timeout(Duration::from_secs(60), deleting.as_mut())
                .await
                .is_err(),
            "not answered while the reader has yet to take the session's end"
        );
        host.stop_holding_for_test();
        held.go.notify_one();
        within(deleting).await.expect("deleted");
        assert!(host.resident(id).is_none(), "forgotten");
        let store = fixture.runtime.store_for_test();
        assert!(!store.session_exists(id).await.expect("reads"), "deleted");
    })
    .await;
}

/// A prompt sent behind a delete the runtime has answered finds the session closed and puts the
/// reader of a session opened again in the first one's place in the table: the delete is answered
/// once the first reader has taken its session's end all the same.
#[tokio::test(start_paused = true)]
async fn a_delete_waits_for_the_reader_a_request_behind_it_put_another_in_place_of() {
    let fixture = Fixture::new(Vec::new()).await;
    let host = Host::new(fixture.runtime.clone(), serving());
    fixture.scripts.give(Vec::new());
    with_editor(Arc::clone(&host), async |editor| {
        let created = within(
            editor
                .connection
                .send_request(NewSessionRequest::new(fixture.work()))
                .block_task(),
        )
        .await
        .expect("created");
        let id = Uuid::parse_str(created.session_id.0.as_ref()).expect("an id");
        let first = host.resident(id).expect("open");
        let closing = host.hold_at_closed_for_test();
        let forgetting = host.hold_at_forgetting_for_test();
        let mut deleting = std::pin::pin!(
            editor
                .connection
                .send_request(DeleteSessionRequest::new(created.session_id.clone()))
                .block_task()
        );
        within(forgetting.reached.notified()).await;
        within(closing.reached.notified()).await;
        host.stop_holding_for_test();
        let prompted = within(
            editor
                .connection
                .send_request(prompt(&created.session_id, "again"))
                .block_task(),
        )
        .await;
        assert!(prompted.is_err(), "the session is gone: {prompted:?}");
        assert!(
            host.resident(id)
                .is_none_or(|open| !Arc::ptr_eq(&open.phase, &first.phase)),
            "the premise: the prompt put another reader in the first one's place"
        );
        forgetting.go.notify_one();
        // The paused clock reaches the bound only once nothing else can run.
        assert!(
            tokio::time::timeout(Duration::from_secs(60), deleting.as_mut())
                .await
                .is_err(),
            "not answered while the first reader has yet to take the session's end"
        );
        closing.go.notify_one();
        within(deleting).await.expect("deleted");
        assert!(host.resident(id).is_none(), "forgotten");
    })
    .await;
}

/// A prompt sent behind a load, and a cancel behind the prompt, stop the turn the prompt started,
/// which answers `cancelled`, whether or not the load has opened the session by then.
#[tokio::test(start_paused = true)]
async fn a_cancel_behind_a_prompt_behind_a_load_stops_its_turn() {
    let fixture = Fixture::new(Vec::new()).await;
    let host = Host::new(fixture.runtime.clone(), serving());
    let gate = tokio_util::sync::CancellationToken::new();
    with_editor(Arc::clone(&host), async |editor| {
        let session = closed_session(&fixture, &editor, vec![vec![
            MockEvent::Text {
                text: "partial".to_string(),
            },
            MockEvent::Hold { gate: gate.clone() },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::EndTurn,
            },
        ]])
        .await;
        let loading = editor
            .connection
            .send_request(LoadSessionRequest::new(session.clone(), fixture.work()));
        let prompting = editor.connection.send_request(prompt(&session, "go"));
        editor
            .connection
            .send_notification(CancelNotification::new(session.clone()))
            .expect("sent");
        within(loading.block_task()).await.expect("loaded");
        let answered = within(prompting.block_task()).await.expect("answered");
        assert_eq!(answered.stop_reason, StopReason::Cancelled);
    })
    .await;
}

/// A close sent behind a load of the same session closes the session the load opens: the load is
/// answered, the close once the session is let go, and a prompt sent after the close is refused as
/// one for a session the editor has not open.
#[tokio::test(start_paused = true)]
async fn a_close_behind_a_load_closes_the_session_the_load_opens() {
    let fixture = Fixture::new(Vec::new()).await;
    let host = Host::new(fixture.runtime.clone(), serving());
    with_editor(Arc::clone(&host), async |editor| {
        let session = closed_session(&fixture, &editor, vec![text_round("ran")]).await;
        let id = Uuid::parse_str(session.0.as_ref()).expect("an id");
        let loading = editor
            .connection
            .send_request(LoadSessionRequest::new(session.clone(), fixture.work()));
        let closing = editor
            .connection
            .send_request(CloseSessionRequest::new(session.clone()));
        within(loading.block_task()).await.expect("loaded");
        within(closing.block_task()).await.expect("closed");
        assert!(
            host.resident(id).is_none(),
            "the editor no longer has it open"
        );
        assert!(
            fixture.runtime.lookup(id).is_none(),
            "the runtime let it go"
        );
        let prompted = within(
            editor
                .connection
                .send_request(prompt(&session, "go"))
                .block_task(),
        )
        .await;
        assert!(prompted.is_err(), "refused once closed: {prompted:?}");
    })
    .await;
}

/// A cancel sent behind a load, with nothing running, stops nothing, and the prompt behind it
/// runs its turn to its end.
#[tokio::test(start_paused = true)]
async fn a_prompt_behind_a_cancel_behind_a_load_runs() {
    let fixture = Fixture::new(Vec::new()).await;
    let host = Host::new(fixture.runtime.clone(), serving());
    with_editor(Arc::clone(&host), async |editor| {
        let session = closed_session(&fixture, &editor, vec![text_round("ran")]).await;
        let loading = editor
            .connection
            .send_request(LoadSessionRequest::new(session.clone(), fixture.work()));
        editor
            .connection
            .send_notification(CancelNotification::new(session.clone()))
            .expect("sent");
        let prompting = editor.connection.send_request(prompt(&session, "go"));
        within(loading.block_task()).await.expect("loaded");
        let answered = within(prompting.block_task()).await.expect("answered");
        assert_eq!(answered.stop_reason, StopReason::EndTurn);
    })
    .await;
}

/// A cancel with nothing running takes its mark back on the session's reader, ahead of the turn a
/// prompt behind it starts, however late any task elsewhere runs: here the cancel is sent from a
/// runtime that ends at once, and the prompt behind it runs its turn to its end.
#[tokio::test(start_paused = true)]
async fn a_prompt_behind_a_cancel_while_idle_runs_whatever_runs_late_elsewhere() {
    let fixture = Fixture::new(Vec::new()).await;
    let host = Host::new(fixture.runtime.clone(), serving());
    fixture.scripts.give(vec![text_round("ran")]);
    with_editor(Arc::clone(&host), async |editor| {
        let created = within(
            editor
                .connection
                .send_request(NewSessionRequest::new(fixture.work()))
                .block_task(),
        )
        .await
        .expect("created");
        let id = Uuid::parse_str(created.session_id.0.as_ref()).expect("an id");
        let session = host.resident(id).expect("open");
        std::thread::spawn(move || {
            let elsewhere = tokio::runtime::Builder::new_current_thread()
                .build()
                .expect("a runtime");
            elsewhere.block_on(async { session.cancel() });
        })
        .join()
        .expect("canceled");
        let answered = within(
            editor
                .connection
                .send_request(prompt(&created.session_id, "go"))
                .block_task(),
        )
        .await
        .expect("answered");
        assert_eq!(answered.stop_reason, StopReason::EndTurn);
    })
    .await;
}

/// A change sent behind an opening that is refused is refused in turn, and nothing is logged as
/// an error: a reader that never opened has no translator to draw the change with, and needs none.
#[tokio::test(start_paused = true)]
async fn a_change_behind_a_refused_opening_is_refused_with_no_error_logged() {
    let fixture = Fixture::new(Vec::new()).await;
    let host = Host::new(fixture.runtime.clone(), serving());
    let logs = meka_base::streams::capture::capture_logs(tracing::Level::ERROR);
    with_editor(Arc::clone(&host), async |editor| {
        let session = SessionId::new(Uuid::new_v4().to_string());
        let loading = editor
            .connection
            .send_request(LoadSessionRequest::new(session.clone(), fixture.work()));
        let changing = editor
            .connection
            .send_request(SetSessionModeRequest::new(session.clone(), "workspace"));
        within(loading.block_task())
            .await
            .expect_err("no session has the id");
        within(changing.block_task())
            .await
            .expect_err("refused behind the opening");
    })
    .await;
    assert_eq!(logs.logged(), "", "nothing failed that a log should report");
}

/// A cancel that arrives once a prompt's turn has ended, and before the reader has read that end,
/// answers the prompt `cancelled`, though its stop finds nothing running and takes its mark back
/// before the end is read.
#[tokio::test(start_paused = true)]
async fn a_cancel_after_the_turn_ended_and_before_the_answer_answers_cancelled() {
    let fixture = Fixture::new(Vec::new()).await;
    let host = Host::new(fixture.runtime.clone(), serving());
    fixture.scripts.give(vec![text_round("done")]);
    with_editor(Arc::clone(&host), async |editor| {
        let created = within(
            editor
                .connection
                .send_request(NewSessionRequest::new(fixture.work()))
                .block_task(),
        )
        .await
        .expect("created");
        let held = host.hold_at_ended_for_test();
        let mut prompting = std::pin::pin!(
            editor
                .connection
                .send_request(prompt(&created.session_id, "go"))
                .block_task()
        );
        within(held.reached.notified()).await;
        editor
            .connection
            .send_notification(CancelNotification::new(created.session_id.clone()))
            .expect("sent");
        // The paused clock reaches the bound only once nothing else can run: the stop has been
        // answered by then, and what it found settled.
        assert!(
            tokio::time::timeout(Duration::from_secs(60), prompting.as_mut())
                .await
                .is_err(),
            "not answered while the reader has yet to read the turn's end"
        );
        host.stop_holding_for_test();
        held.go.notify_one();
        let answered = within(prompting).await.expect("answered");
        assert_eq!(answered.stop_reason, StopReason::Cancelled);
    })
    .await;
}

/// A close that arrives once a prompt's turn has ended and its end been read, before the prompt
/// is answered, answers it `cancelled` though the turn completed: the protocol has a close cancel
/// the session's work as `session/cancel` does.
#[tokio::test(start_paused = true)]
async fn a_close_before_a_prompt_is_answered_answers_it_cancelled_though_its_turn_completed() {
    let fixture = Fixture::new(Vec::new()).await;
    let host = Host::new(fixture.runtime.clone(), serving());
    fixture.scripts.give(vec![text_round("done")]);
    with_editor(Arc::clone(&host), async |editor| {
        let created = within(
            editor
                .connection
                .send_request(NewSessionRequest::new(fixture.work()))
                .block_task(),
        )
        .await
        .expect("created");
        let held = host.hold_at_answering_for_test();
        let mut prompting = std::pin::pin!(
            editor
                .connection
                .send_request(prompt(&created.session_id, "go"))
                .block_task()
        );
        within(held.reached.notified()).await;
        let closing = editor
            .connection
            .send_request(CloseSessionRequest::new(created.session_id.clone()));
        // The paused clock reaches the bound only once nothing else can run: the close has been
        // counted by then.
        assert!(
            tokio::time::timeout(Duration::from_secs(60), prompting.as_mut())
                .await
                .is_err(),
            "not answered while the reader is held"
        );
        host.stop_holding_for_test();
        held.go.notify_one();
        let answered = within(prompting).await.expect("answered");
        assert_eq!(answered.stop_reason, StopReason::Cancelled);
        within(closing.block_task()).await.expect("closed");
    })
    .await;
}

/// A close of a session the editor does not have open is answered as closed, as the protocol has
/// closing be idempotent: one closed already, one that never existed, and an id of any shape.
#[tokio::test(start_paused = true)]
async fn a_close_of_a_session_not_open_is_answered_as_closed() {
    let fixture = Fixture::new(Vec::new()).await;
    let host = Host::new(fixture.runtime.clone(), serving());
    with_editor(Arc::clone(&host), async |editor| {
        let closed = closed_session(&fixture, &editor, Vec::new()).await;
        for named in [
            closed,
            SessionId::new(Uuid::new_v4().to_string()),
            SessionId::new("not an id"),
        ] {
            within(
                editor
                    .connection
                    .send_request(CloseSessionRequest::new(named.clone()))
                    .block_task(),
            )
            .await
            .unwrap_or_else(|error| panic!("{named:?} is answered as closed: {error:?}"));
        }
    })
    .await;
}

/// Each door that names roots takes them through the one acceptor: every entry that cannot be a
/// root (missing, a file, one of Meka's own directories, a directory the sandbox masks) is named in
/// one `InvalidParams`, and a directory named through a link is recorded, and listed, as the
/// directory itself.
#[tokio::test(start_paused = true)]
async fn the_editor_s_roots_are_refused_by_name_unless_each_can_be_a_root_and_kept_canonical() {
    let fixture = Fixture::new(Vec::new()).await;
    let host = Host::new(fixture.runtime.clone(), Serving {
        directories: fixture.directories(),
        ..serving()
    });
    let work = fixture.work();
    let shared = work.join("shared");
    std::fs::create_dir(&shared).expect("a directory");
    let file = work.join("file");
    std::fs::write(&file, "x").expect("a file");
    let own = fixture
        .directories()
        .config_dir()
        .expect("the installation's config directory")
        .to_path_buf();
    let refused: Vec<_> = [work.join("missing"), file, own]
        .into_iter()
        .chain(cfg!(unix).then(|| std::path::PathBuf::from("/tmp")))
        .collect();
    #[cfg(unix)]
    let named = {
        let link = work.join("link");
        std::os::unix::fs::symlink(&shared, &link).expect("a link");
        link
    };
    #[cfg(not(unix))]
    let named = shared.clone();
    let canonical = meka_base::workspace::canonical_for_test(&shared);
    let says_each = |answer: Result<(), agent_client_protocol::Error>, door: &str| {
        let error = answer.expect_err(door);
        assert_eq!(
            error.code,
            agent_client_protocol::ErrorCode::INVALID_PARAMS,
            "{door}"
        );
        let data = error
            .data
            .as_ref()
            .and_then(|data| data.as_str())
            .unwrap_or_default();
        for root in &refused {
            assert!(
                data.contains(&format!("'{}'", root.display())),
                "{door} names {}: {data}",
                root.display()
            );
        }
    };
    with_editor(Arc::clone(&host), async |editor| {
        let listed = async |session: &SessionId| {
            within(
                editor
                    .connection
                    .send_request(ListSessionsRequest::new())
                    .block_task(),
            )
            .await
            .expect("listed")
            .sessions
            .into_iter()
            .find(|listed| listed.session_id == *session)
            .expect("its row")
            .additional_directories
        };
        let new = |roots: Vec<std::path::PathBuf>| {
            editor
                .connection
                .send_request(NewSessionRequest::new(fixture.work()).additional_directories(roots))
                .block_task()
        };
        says_each(within(new(refused.clone())).await.map(drop), "session/new");
        let created = within(new(vec![named.clone()])).await.expect("created");
        assert_eq!(
            listed(&created.session_id).await,
            std::slice::from_ref(&canonical)
        );

        let source = closed_session(&fixture, &editor, Vec::new()).await;
        let load = |roots| {
            LoadSessionRequest::new(source.clone(), fixture.work()).additional_directories(roots)
        };
        let resume = |roots| {
            ResumeSessionRequest::new(source.clone(), fixture.work()).additional_directories(roots)
        };
        let fork = |roots| {
            ForkSessionRequest::new(source.clone(), fixture.work()).additional_directories(roots)
        };
        says_each(
            within(
                editor
                    .connection
                    .send_request(load(refused.clone()))
                    .block_task(),
            )
            .await
            .map(drop),
            "session/load",
        );
        says_each(
            within(
                editor
                    .connection
                    .send_request(resume(refused.clone()))
                    .block_task(),
            )
            .await
            .map(drop),
            "session/resume",
        );
        says_each(
            within(
                editor
                    .connection
                    .send_request(fork(refused.clone()))
                    .block_task(),
            )
            .await
            .map(drop),
            "session/fork",
        );
        let forked = within(
            editor
                .connection
                .send_request(fork(vec![named.clone()]))
                .block_task(),
        )
        .await
        .expect("forked");
        assert_eq!(
            listed(&forked.session_id).await,
            std::slice::from_ref(&canonical)
        );
        within(
            editor
                .connection
                .send_request(load(vec![named.clone()]))
                .block_task(),
        )
        .await
        .expect("loaded");
        assert_eq!(listed(&source).await, std::slice::from_ref(&canonical));
    })
    .await;
}

/// An editor is asked the kinds of elicitation it advertised, and none when it advertised
/// neither.
#[test]
fn an_editor_shows_the_kinds_of_elicitation_it_advertised() {
    for (advertised, shown) in [
        (serde_json::json!({}), None),
        (serde_json::json!({ "elicitation": {} }), None),
        (
            serde_json::json!({ "elicitation": { "form": {} } }),
            Some((true, false)),
        ),
        (
            serde_json::json!({ "elicitation": { "url": {} } }),
            Some((false, true)),
        ),
        (
            serde_json::json!({ "elicitation": { "form": {}, "url": {} } }),
            Some((true, true)),
        ),
    ] {
        let capabilities: ClientCapabilities =
            serde_json::from_value(advertised.clone()).expect("capabilities");
        assert_eq!(
            elicits(&capabilities).map(|kinds| (kinds.form, kinds.url)),
            shown,
            "{advertised}"
        );
    }
}

/// The marks the request layer made before the reader had the snapshot are the translator's once
/// it is built, in their order: the editor's own change draws nothing, and a turn that fails after
/// the host's stop answers `cancelled`.
#[tokio::test(start_paused = true)]
async fn the_marks_made_before_the_snapshot_are_the_translator_s_once_it_is_built() {
    let fixture = Fixture::new(Vec::new()).await;
    let session = fixture
        .session(Permission::Read, vec![vec![MockEvent::Fail {
            message: "upstream broke".to_string(),
        }]])
        .await;
    let mut subscription = within(session.attach(super::super::tests::editor()))
        .await
        .expect("attached");
    let attached = within(subscription.next()).await.expect("its snapshot");
    let Event::Attached(snapshot) = &*attached.event else {
        panic!("the first event is the snapshot: {attached:?}");
    };
    let mut translator = Translator {
        updates: None,
        early: vec![
            Early::Asking(SettingChange::Level(Permission::Workspace)),
            Early::Stopped(None, HostStop::new()),
        ],
        cancels: 0,
    };
    translator.ready(Updates::new(
        snapshot,
        EditorThread::Empty,
        SharedClientState::default(),
        false,
    ));
    let mut updates = translator.updates.expect("ready");
    within(session.set(SettingChange::Level(Permission::Workspace)))
        .await
        .expect("set");
    within(session.start(super::super::tests::says("go")))
        .await
        .expect("admitted");
    let mut said = Vec::new();
    loop {
        let published = within(subscription.next())
            .await
            .expect("the session goes on");
        said.extend(updates.take(&published.event));
        if matches!(
            &*published.event,
            Event::Turn(meka_runtime::event::TurnEvent::Ended(_))
        ) {
            break;
        }
    }
    let lines = super::super::tests::lines(&said);
    assert!(
        !lines.iter().any(|line| line.starts_with("mode ")),
        "{lines:?}"
    );
    assert!(lines.contains(&"ended cancelled".to_string()), "{lines:?}");
}

/// An item that arrives for a session whose turn on it is refused before it starts is said, its
/// failure and what became of the item, once the reader has read what was published, though no
/// turn's end follows to say it.
#[tokio::test(start_paused = true)]
async fn an_inbox_turn_refused_before_it_starts_is_said_once_read() {
    let fixture = Fixture::new(Vec::new()).await;
    let host = Host::new(fixture.runtime.clone(), serving());
    fixture.scripts.give(Vec::new());
    with_editor(Arc::clone(&host), async |mut editor| {
        let created = within(
            editor
                .connection
                .send_request(NewSessionRequest::new(fixture.work()))
                .block_task(),
        )
        .await
        .expect("created");
        let id = Uuid::parse_str(created.session_id.0.as_ref()).expect("an id");
        // Another hand moves the row to a profile the installation does not have.
        fixture
            .runtime
            .store_for_test()
            .update_session(id, meka_store::SessionPatch {
                profile: Some("retired".to_string()),
                ..meka_store::SessionPatch::default()
            })
            .await
            .expect("moved");
        let session = host.resident(id).expect("open");
        within(session.handle.enqueue(meka_runtime::handle::NewInboxItem {
            class: meka_base::conversation::InboxClass::Followup,
            source: Some("test".to_string()),
            body: "read me".to_string(),
            key: None,
        }))
        .await
        .expect("enqueued");
        let said = within(async {
            let mut said = Vec::new();
            while !said
                .iter()
                .any(|text: &String| text.starts_with("[Meka warn] The inbox turn failed: "))
            {
                let notification = editor.updates.recv().await.expect("the editor is told");
                if let SessionUpdate::AgentMessageChunk(chunk) = notification.update
                    && let ContentBlock::Text(text) = chunk.content
                {
                    said.push(text.text);
                }
            }
            said
        })
        .await;
        assert!(
            said.iter()
                .any(|text| text.starts_with("[Meka warn] The inbox turn failed: ")),
            "{said:?}"
        );
    })
    .await;
}

/// A local command sent while a turn the session opened itself runs goes to its own door: `/task`
/// and `/status` are answered with what they show and a turn's end that spent nothing, and
/// `/rewind` is refused in the runtime's words; the turn goes on to its end.
#[tokio::test(start_paused = true)]
async fn a_local_command_sent_while_the_session_s_own_turn_runs_goes_to_its_door() {
    let fixture = Fixture::new(Vec::new()).await;
    let host = Host::new(fixture.runtime.clone(), serving());
    let gate = tokio_util::sync::CancellationToken::new();
    fixture.scripts.give(vec![vec![
        MockEvent::Text {
            text: "working on it".to_string(),
        },
        MockEvent::Hold { gate: gate.clone() },
        MockEvent::MessageEnd {
            stop_reason: MockStopReason::EndTurn,
        },
    ]]);
    with_editor(Arc::clone(&host), async |mut editor| {
        let created = within(
            editor
                .connection
                .send_request(NewSessionRequest::new(fixture.work()))
                .block_task(),
        )
        .await
        .expect("created");
        let session = created.session_id;
        let id = Uuid::parse_str(session.0.as_ref()).expect("an id");
        let open = host.resident(id).expect("open");
        let mut watching = within(open.handle.attach(meka_runtime::observer::Observer {
            misses_nothing: true,
            ..meka_runtime::observer::Observer::default()
        }))
        .await
        .expect("attached");
        within(open.handle.enqueue(meka_runtime::handle::NewInboxItem {
            class: meka_base::conversation::InboxClass::Followup,
            source: Some("test".to_string()),
            body: "read me".to_string(),
            key: None,
        }))
        .await
        .expect("enqueued");
        // The turn the session opened on the item holds at its gate once its words have come.
        within(async {
            loop {
                let notification = editor.updates.recv().await.expect("the editor is told");
                if let SessionUpdate::AgentMessageChunk(chunk) = notification.update
                    && let ContentBlock::Text(text) = chunk.content
                    && text.text == "working on it"
                {
                    break;
                }
            }
        })
        .await;
        assert!(
            matches!(
                open.handle.live().state,
                meka_runtime::event::SessionState::Busy(meka_runtime::event::Work::Turn {
                    source: meka_base::turn::TurnSource::Inbox,
                    ..
                })
            ),
            "the premise: the session's own turn runs"
        );
        let sent = async |words: &str| {
            within(
                editor
                    .connection
                    .send_request(prompt(&session, words))
                    .block_task(),
            )
            .await
        };

        let listed = sent("/task").await.expect("the tasks are listed");
        assert_eq!(listed.stop_reason, StopReason::EndTurn);
        assert_eq!(listed.usage.map(|usage| usage.total_tokens), Some(0));
        // Each a paragraph of its own: the turn may be streaming its reply around it.
        assert_eq!(replies(&mut editor.updates), [format!(
            "\n\n{}\n\n",
            meka_host::render::task::no_tasks()
        )]);
        let shown = sent("/status").await.expect("the status is shown");
        assert_eq!(shown.stop_reason, StopReason::EndTurn);
        let said = replies(&mut editor.updates);
        assert!(
            said.iter().any(|said| {
                said.starts_with("\n\n```\nSession status") && said.ends_with("\n```\n\n")
            }),
            "{said:?}"
        );
        let refused = sent("/rewind")
            .await
            .expect_err("the rewind waits for idle");
        assert_eq!(
            refused.code,
            agent_client_protocol::ErrorCode::INVALID_PARAMS
        );
        assert_eq!(
            refused.data,
            Some(serde_json::json!(
                "cannot rewind the conversation while a turn is in flight; cancel it first"
            ))
        );
        gate.cancel();
        within(async {
            while let Some(published) = watching.next().await {
                if matches!(
                    &*published.event,
                    Event::Turn(meka_runtime::event::TurnEvent::Ended(_))
                ) {
                    break;
                }
            }
        })
        .await;
    })
    .await;
}

/// A compaction refused before it began takes no compaction's end, and one that began takes its
/// own: a second `/compact`, refused while the first runs and taken by the reader once the first's
/// end has been read, is answered with the runtime's refusal, and the first with its own end, which
/// spent what its rounds did.
#[tokio::test(start_paused = true)]
async fn a_compact_refused_while_one_runs_takes_none_of_its_end() {
    let fixture = Fixture::new(Vec::new()).await;
    let host = Host::new(fixture.runtime.clone(), serving());
    let gate = tokio_util::sync::CancellationToken::new();
    fixture.scripts.give(vec![
        text_round("one"),
        vec![
            MockEvent::Hold { gate: gate.clone() },
            MockEvent::Text {
                text: "Nothing to keep.".to_string(),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::EndTurn,
            },
        ],
        vec![
            MockEvent::Usage { input_tokens: 1234 },
            MockEvent::Text {
                text: "a summary".to_string(),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::EndTurn,
            },
        ],
    ]);
    with_editor(Arc::clone(&host), async |editor| {
        let created = within(
            editor
                .connection
                .send_request(NewSessionRequest::new(fixture.work()))
                .block_task(),
        )
        .await
        .expect("created");
        let session = created.session_id;
        within(
            editor
                .connection
                .send_request(prompt(&session, "first"))
                .block_task(),
        )
        .await
        .expect("the first turn ran");
        let id = Uuid::parse_str(session.0.as_ref()).expect("an id");
        let mut watching = within(host.resident(id).expect("open").handle.attach(
            meka_runtime::observer::Observer {
                misses_nothing: true,
                ..meka_runtime::observer::Observer::default()
            },
        ))
        .await
        .expect("attached");
        let held = host.read_ends_ahead_of_compaction_errors_for_test();
        let running = editor.connection.send_request(prompt(&session, "/compact"));
        within(async {
            while let Some(published) = watching.next().await {
                if let Event::Turn(meka_runtime::event::TurnEvent::Started(opening)) =
                    &*published.event
                    && opening.source == meka_base::turn::TurnSource::Compaction
                {
                    break;
                }
            }
        })
        .await;
        let second = editor.connection.send_request(prompt(&session, "/compact"));
        // The reader holds the second's refusal, and reads the first's end before it.
        within(held.notified()).await;
        gate.cancel();
        let refused = within(second.block_task())
            .await
            .expect_err("the second is refused");
        assert_eq!(
            refused.data,
            Some(serde_json::json!(
                "cannot compact the conversation while a turn is in flight; cancel it first"
            ))
        );
        let compacted = within(running.block_task())
            .await
            .expect("the first is answered");
        assert_eq!(compacted.stop_reason, StopReason::EndTurn);
        assert_eq!(compacted.usage.map(|usage| usage.input_tokens), Some(1234));
    })
    .await;
}

/// A compaction that began and failed takes its own end, though its answer is an error as a
/// refusal's is, and leaves none for the next: the first `/compact`, whose checkpoint and summary
/// both fail, is answered with its failure, and the second with its own end, which spent what its
/// rounds did.
#[tokio::test(start_paused = true)]
async fn a_compaction_that_failed_once_it_began_takes_its_own_end() {
    let fixture = Fixture::new(Vec::new()).await;
    let host = Host::new(fixture.runtime.clone(), serving());
    let broke = |message: &str| {
        vec![MockEvent::Fail {
            message: message.to_string(),
        }]
    };
    fixture.scripts.give(vec![
        text_round("one"),
        broke("the checkpoint broke"),
        broke("the summary broke"),
        text_round("Nothing to keep."),
        vec![
            MockEvent::Usage { input_tokens: 99 },
            MockEvent::Text {
                text: "a summary".to_string(),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::EndTurn,
            },
        ],
    ]);
    with_editor(Arc::clone(&host), async |editor| {
        let created = within(
            editor
                .connection
                .send_request(NewSessionRequest::new(fixture.work()))
                .block_task(),
        )
        .await
        .expect("created");
        let session = created.session_id;
        let sent = async |words: &str| {
            within(
                editor
                    .connection
                    .send_request(prompt(&session, words))
                    .block_task(),
            )
            .await
        };
        sent("first").await.expect("the first turn ran");
        let failed = sent("/compact")
            .await
            .expect_err("the first compaction failed");
        assert_eq!(
            failed.code,
            agent_client_protocol::ErrorCode::INTERNAL_ERROR
        );
        let compacted = sent("/compact").await.expect("the second compaction ran");
        assert_eq!(compacted.stop_reason, StopReason::EndTurn);
        assert_eq!(compacted.usage.map(|usage| usage.input_tokens), Some(99));
    })
    .await;
}

/// A turn's end read ahead of the admission of the prompt that started it is kept for that
/// prompt, which is answered with it once the admission arrives.
#[tokio::test(start_paused = true)]
async fn a_turn_s_end_read_ahead_of_its_admission_answers_the_prompt() {
    let fixture = Fixture::new(Vec::new()).await;
    let host = Host::new(fixture.runtime.clone(), serving());
    host.read_ends_ahead_of_admissions_for_test();
    fixture.scripts.give(vec![text_round("answered")]);
    with_editor(Arc::clone(&host), async |mut editor| {
        let created = within(
            editor
                .connection
                .send_request(NewSessionRequest::new(fixture.work()))
                .block_task(),
        )
        .await
        .expect("created");
        let answered = within(
            editor
                .connection
                .send_request(prompt(&created.session_id, "go"))
                .block_task(),
        )
        .await
        .expect("answered");
        assert_eq!(answered.stop_reason, StopReason::EndTurn);
        assert!(replies(&mut editor.updates).contains(&"answered".to_string()));
    })
    .await;
}

/// A real 1x1 PNG, which a prompt's image is decoded from ahead of the door that asks whether the
/// session reads one.
const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";

/// A prompt for `session` that is one image.
fn image_prompt(session: &SessionId) -> PromptRequest {
    PromptRequest::new(session.clone(), vec![ContentBlock::Image(
        ImageContent::new(PNG, "image/png"),
    )])
}

/// An image for a session whose profile the configuration lost goes past the door, which has no
/// vision to ask for, and is refused as any prompt on that session is: for the profile that is
/// gone, the record having been told once the configuration lost it.
#[tokio::test(start_paused = true)]
async fn an_image_for_a_session_whose_profile_is_gone_is_refused_for_the_profile() {
    let fixture = Fixture::new(Vec::new()).await;
    let host = Host::new(fixture.runtime.clone(), serving());
    fixture.scripts.give(Vec::new());
    with_editor(Arc::clone(&host), async |editor| {
        let created = within(
            editor
                .connection
                .send_request(NewSessionRequest::new(fixture.work()))
                .block_task(),
        )
        .await
        .expect("created");
        let session = created.session_id;
        within(
            editor
                .connection
                .send_request(SetSessionConfigOptionRequest::new(
                    session.clone(),
                    super::super::options::PROFILE_CONFIG_ID,
                    SessionConfigValueId::new("other"),
                ))
                .block_task(),
        )
        .await
        .expect("on 'other'");
        within(
            fixture
                .runtime
                .apply(meka_runtime::apply::InstallationEdit::RemoveProfile {
                    name: "other".to_string(),
                }),
        )
        .await
        .expect("'other' removed");
        // A change of the session's own tells its record again, read before the change answers.
        within(
            editor
                .connection
                .send_request(SetSessionModeRequest::new(session.clone(), "workspace"))
                .block_task(),
        )
        .await
        .expect("the level set");

        let refused = within(
            editor
                .connection
                .send_request(image_prompt(&session))
                .block_task(),
        )
        .await
        .expect_err("refused");
        let gone = acp_error_for(
            &MekaError::ProfileNotConfigured {
                name: "other".to_string(),
                known: vec!["mock".to_string()],
            },
            false,
        );
        assert_eq!(refused.code, gone.code);
        assert_eq!(refused.data, gone.data);
    })
    .await;
}

/// An image for a session still opening, whose reader holds no record yet, goes past the door to
/// the engine, whose admission refuses it as the door would have, in the same words.
#[tokio::test(start_paused = true)]
async fn an_image_for_a_session_still_opening_goes_to_the_engine() {
    let fixture = Fixture::new(Vec::new()).await;
    let host = Host::new(fixture.runtime.clone(), serving());
    with_editor(Arc::clone(&host), async |editor| {
        let session = closed_session(&fixture, &editor, Vec::new()).await;
        within(
            fixture
                .runtime
                .apply(meka_runtime::apply::InstallationEdit::EditProfile {
                    name: "mock".to_string(),
                    changes: meka_runtime::installation::profile::ProfileChanges {
                        vision: meka_runtime::installation::Patch::Set(false),
                        ..Default::default()
                    },
                    default: false,
                }),
        )
        .await
        .expect("'mock' reads no images");
        let id = Uuid::parse_str(session.0.as_ref()).expect("an id");
        // Stalled ahead of the reader's attach, so the reader holds no snapshot until it is let go.
        let go_on = fixture
            .runtime
            .session_with(id, OpenOptions::default())
            .stall_for_test();
        let loading = editor
            .connection
            .send_request(LoadSessionRequest::new(session.clone(), fixture.work()));
        let prompting = editor.connection.send_request(image_prompt(&session));
        // Past the door: nothing can run until the session is let go.
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(
            host.resident(id)
                .is_some_and(|open| open.refuse_images(1).is_ok()),
            "the premise: the reader holds no record, which would refuse the image"
        );
        go_on.send(()).expect("the session is stalled");
        within(loading.block_task()).await.expect("loaded");
        let refused = within(prompting.block_task()).await.expect_err("refused");
        let door = acp_error_for(
            &MekaError::ProfileReadsNoImages {
                profile: "mock".to_string(),
            },
            false,
        );
        assert_eq!(refused.code, door.code);
        assert_eq!(refused.data, door.data);
    })
    .await;
}

/// A reader that joins a session while a compaction of it runs is shown that compaction's card
/// opened before it is told how it ended, as a reader that saw it start is.
#[tokio::test(start_paused = true)]
async fn a_session_loaded_while_it_compacts_is_shown_the_compaction_open_before_its_end() {
    use agent_client_protocol::v1::schema::ToolCallStatus;
    use meka_runtime::event::{CompactionEvent, TurnEvent};

    let fixture = Fixture::new(Vec::new()).await;
    let host = Host::new(fixture.runtime.clone(), serving());
    let gate = tokio_util::sync::CancellationToken::new();
    let session = fixture
        .session(Permission::Read, vec![
            text_round("one"),
            vec![
                MockEvent::Hold { gate: gate.clone() },
                MockEvent::Text {
                    text: "Nothing to keep.".to_string(),
                },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::EndTurn,
                },
            ],
            text_round("a summary"),
        ])
        .await;
    let id = session.id().expect("its row");
    let mut watching = within(session.attach(meka_runtime::observer::Observer {
        misses_nothing: true,
        ..meka_runtime::observer::Observer::default()
    }))
    .await
    .expect("attached");
    within(session.start(super::super::tests::says("first")))
        .await
        .expect("admitted");
    within(async {
        while let Some(published) = watching.next().await {
            if let Event::Turn(TurnEvent::Ended(_)) = &*published.event {
                break;
            }
        }
    })
    .await;
    let compacting = session.compact(meka_runtime::edits::Compact::default());
    within(async {
        while let Some(published) = watching.next().await {
            if let Event::Compaction(CompactionEvent::Started { .. }) = &*published.event {
                break;
            }
        }
    })
    .await;
    with_editor(Arc::clone(&host), async |mut editor| {
        within(
            editor
                .connection
                .send_request(LoadSessionRequest::new(
                    SessionId::new(id.to_string()),
                    fixture.work(),
                ))
                .block_task(),
        )
        .await
        .expect("loaded");
        gate.cancel();
        within(compacting).await.expect("compacted");
        let mut seen = Vec::new();
        within(async {
            loop {
                let notification = editor.updates.recv().await.expect("the editor is told");
                match notification.update {
                    SessionUpdate::ToolCall(call) => {
                        seen.push(format!("open {} {:?}", call.tool_call_id.0, call.status));
                    }
                    SessionUpdate::ToolCallUpdate(update) => {
                        let ended = update.fields.status == Some(ToolCallStatus::Completed);
                        seen.push(format!(
                            "update {} {:?}",
                            update.tool_call_id.0, update.fields.status
                        ));
                        if ended {
                            break;
                        }
                    }
                    _ => {}
                }
            }
        })
        .await;
        let ended = seen.last().expect("an end").clone();
        let card = ended.split(' ').nth(1).expect("an id").to_string();
        assert!(
            seen.iter()
                .any(|line| line.starts_with(&format!("open {card} "))),
            "the compaction's card is opened before its end: {seen:?}"
        );
    })
    .await;
}

/// What a load of `session` replays to the editor, once the session is closed and what the editor
/// was told of it before is set aside.
async fn reloaded(
    fixture: &Fixture,
    editor: &mut Editor,
    session: &SessionId,
) -> Vec<SessionUpdate> {
    within(
        editor
            .connection
            .send_request(CloseSessionRequest::new(session.clone()))
            .block_task(),
    )
    .await
    .expect("closed");
    while editor.updates.try_recv().is_ok() {}
    within(
        editor
            .connection
            .send_request(LoadSessionRequest::new(session.clone(), fixture.work()))
            .block_task(),
    )
    .await
    .expect("loaded");
    let mut replayed = Vec::new();
    while let Ok(notification) = editor.updates.try_recv() {
        replayed.push(notification.update);
    }
    replayed
}

/// `session/load` replays the whole of a history that takes more than one read, whether or not its
/// last read is a full one: every prompt and every reply, once and in the order they were said.
#[tokio::test(start_paused = true)]
async fn a_load_replays_the_whole_of_a_history_longer_than_one_read() {
    let fixture = Fixture::new(Vec::new()).await;
    let host = Host::new(fixture.runtime.clone(), serving());
    with_editor(Arc::clone(&host), async |mut editor| {
        for turns in [REPLAY_PAGE_ENTRIES * 2, REPLAY_PAGE_ENTRIES * 2 + 1] {
            fixture.scripts.give(
                (0..turns)
                    .map(|turn| text_round(&format!("r{turn}")))
                    .collect(),
            );
            fixture.scripts.give(Vec::new());
            let created = within(
                editor
                    .connection
                    .send_request(NewSessionRequest::new(fixture.work()))
                    .block_task(),
            )
            .await
            .expect("created");
            let session = created.session_id;
            for turn in 0..turns {
                within(
                    editor
                        .connection
                        .send_request(prompt(&session, &format!("p{turn}")))
                        .block_task(),
                )
                .await
                .expect("answered");
            }
            let mut replayed = Vec::new();
            for update in reloaded(&fixture, &mut editor, &session).await {
                let (SessionUpdate::UserMessageChunk(chunk)
                | SessionUpdate::AgentMessageChunk(chunk)) = update
                else {
                    continue;
                };
                if let ContentBlock::Text(text) = chunk.content {
                    replayed.push(text.text);
                }
            }
            let said: Vec<String> = (0..turns)
                .flat_map(|turn| [format!("p{turn}"), format!("r{turn}")])
                .collect();
            assert_eq!(replayed, said, "{turns} turns");
        }
    })
    .await;
}

/// A load replays a prompt's image with the bytes the store holds for it.
#[tokio::test(start_paused = true)]
async fn a_load_replays_a_prompt_s_image_with_its_bytes() {
    let fixture = Fixture::new(Vec::new()).await;
    let host = Host::new(fixture.runtime.clone(), serving());
    fixture.scripts.give(vec![text_round("Seen.")]);
    fixture.scripts.give(Vec::new());
    with_editor(Arc::clone(&host), async |mut editor| {
        let created = within(
            editor
                .connection
                .send_request(NewSessionRequest::new(fixture.work()))
                .block_task(),
        )
        .await
        .expect("created");
        let session = created.session_id;
        within(
            editor
                .connection
                .send_request(image_prompt(&session))
                .block_task(),
        )
        .await
        .expect("answered");
        let images: Vec<ImageContent> = reloaded(&fixture, &mut editor, &session)
            .await
            .into_iter()
            .filter_map(|update| match update {
                SessionUpdate::UserMessageChunk(chunk) => match chunk.content {
                    ContentBlock::Image(image) => Some(image),
                    _ => None,
                },
                _ => None,
            })
            .collect();
        let [image] = images.as_slice() else {
            panic!("one image replayed: {images:?}");
        };
        assert_eq!(image.mime_type, "image/png");
        assert_eq!(image.data, PNG);
    })
    .await;
}

/// A load replays the call a reply had written before a stop cut it: its card opens and, since
/// the call never ran, closes as failed. The call the reply was still writing, which the editor
/// was never shown, is not replayed.
#[tokio::test(start_paused = true)]
async fn a_load_replays_the_call_a_reply_cut_short_had_written_and_closes_it_as_failed() {
    use agent_client_protocol::v1::schema::ToolCallStatus;
    let fixture = Fixture::new(Vec::new()).await;
    let host = Host::new(fixture.runtime.clone(), serving());
    let gate = tokio_util::sync::CancellationToken::new();
    fixture.scripts.give(vec![vec![
        MockEvent::Text {
            text: "Reading".to_string(),
        },
        MockEvent::ToolUseStart {
            id: "t1".to_string(),
            name: "file_read".to_string(),
        },
        MockEvent::ToolUseEnd {
            input: serde_json::json!({"path": "a"}),
        },
        MockEvent::Place { place: 1 },
        MockEvent::ToolUseStart {
            id: "t2".to_string(),
            name: "file_read".to_string(),
        },
        MockEvent::Hold { gate: gate.clone() },
        MockEvent::MessageEnd {
            stop_reason: MockStopReason::ToolUse,
        },
    ]]);
    fixture.scripts.give(Vec::new());
    with_editor(Arc::clone(&host), async |mut editor| {
        let created = within(
            editor
                .connection
                .send_request(NewSessionRequest::new(fixture.work()))
                .block_task(),
        )
        .await
        .expect("created");
        let session = created.session_id;
        let prompting = editor.connection.send_request(prompt(&session, "go"));
        // The reply has written its call once the editor is shown the call's card.
        within(async {
            loop {
                let notification = editor.updates.recv().await.expect("the editor is told");
                if matches!(notification.update, SessionUpdate::ToolCall(_)) {
                    break;
                }
            }
        })
        .await;
        editor
            .connection
            .send_notification(CancelNotification::new(session.clone()))
            .expect("sent");
        let answered = within(prompting.block_task()).await.expect("answered");
        assert_eq!(answered.stop_reason, StopReason::Cancelled);
        while let Ok(notification) = editor.updates.try_recv() {
            assert!(
                !matches!(notification.update, SessionUpdate::ToolCall(_)),
                "the call the stop found unfinished is not shown: {notification:?}"
            );
        }
        let id = Uuid::parse_str(session.0.as_ref()).expect("an id");
        let history = within(
            fixture
                .runtime
                .catalog()
                .history(id, HistoryEdge::Before(None), 8),
        )
        .await
        .expect("the history reads");
        assert!(
            history.entries.iter().any(|recorded| matches!(
                &recorded.row,
                Row::Message { reply: Some(reply), .. }
                    if reply.cut == Some(meka_base::conversation::ReplyCut::Stopped)
            )),
            "the stop cut the reply"
        );
        assert!(
            history.entries.iter().any(|recorded| matches!(
                &recorded.row,
                Row::Message { body, .. } if body.tool_uses().len() == 2
            )),
            "the reply records both calls"
        );
        let mut cards = Vec::new();
        for update in reloaded(&fixture, &mut editor, &session).await {
            match update {
                SessionUpdate::ToolCall(call) => {
                    cards.push((call.tool_call_id.0.to_string(), Some(call.status)));
                }
                SessionUpdate::ToolCallUpdate(update) => {
                    cards.push((update.tool_call_id.0.to_string(), update.fields.status));
                }
                _ => {}
            }
        }
        assert_eq!(cards, [
            ("t1".to_string(), Some(ToolCallStatus::InProgress)),
            ("t1".to_string(), Some(ToolCallStatus::Failed)),
        ]);
    })
    .await;
}
