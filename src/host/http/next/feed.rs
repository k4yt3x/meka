//! `GET /v1/sessions/{id}/feed` and `GET /v1/feed` on the runtime, and the stream every reader of
//! a session's events is served through, a turn's own among them: one observer and one
//! [`Reader`] a connection, attached again after the last event it was handed when it falls
//! behind, as a reconnect would be.

use std::convert::Infallible;

use axum::{
    extract::{Path, Query, State},
    http::HeaderMap,
    response::{Response, sse::Event as SseFrame},
};
use futures::{Stream, StreamExt as _};
use meka_base::{error::MekaError, frontend::APPROVAL_TIMEOUT};
use uuid::Uuid;

use super::{
    frames::{Out, Reader, ReaderTerms, RecordDue, ServerFeed},
    state::ServeState,
};
use crate::{
    host::http::{
        errors::ProblemDetail,
        handlers::{
            sessions::capabilities_from_row,
            turn::{
                ServerStreamQuery, StreamQuery, last_event_id_of, session_not_loaded, sse_response,
                subagent_feed_attended, subagent_not_running,
            },
        },
        http_frontend::SessionCapabilities,
        reattach::agent_build_problem,
        scope,
        sse::SseEvent,
    },
    runtime::{
        catalog::Listed,
        event::{ClosedBecause, Event, EventId, Published, ReadFrom},
        handle::SessionHandle,
        observer::{ElicitationKinds, Observer, Subscription},
        process::Runtime,
        stream::ProcessEvent,
    },
};

/// How many sessions up a sub-agent's feed looks for the root whose capabilities it is read
/// under: a chain that does not end by then is a store's damage, read under the defaults.
const DEEPEST_SPAWN: usize = 32;

/// Where a reader's subscription comes from, and so where it attaches again.
pub(crate) enum Source {
    /// The session's handle: a driver's, whose observer may keep it loaded and answer.
    Handle(SessionHandle),
    /// The session watched while it is resident here: a reader's, or a sub-agent's.
    Watched(Uuid),
}

impl Source {
    async fn attach(
        &self,
        runtime: &Runtime,
        observer: Observer,
    ) -> Result<Subscription, MekaError> {
        match self {
            Self::Handle(handle) => handle.attach(observer).await,
            Self::Watched(id) => runtime.observe(*id, observer).await,
        }
    }
}

/// One reader of a session's events, as its stream is served.
pub(crate) struct Reading {
    pub(crate) source: Source,
    /// What it attached as, which it attaches again as.
    pub(crate) observer: Observer,
    pub(crate) reader: Reader,
    /// The turn whose end ends the stream: a turn's own stream. None for a feed, which ends with
    /// the session, the connection or the drain.
    pub(crate) ends_with: Option<Uuid>,
    /// The stream of a turn it holds, whose lag the runtime stops the turn for when it is the only
    /// reader: caught up all the same, it keeps the lag for that turn's end.
    pub(crate) holds_the_turn: bool,
}

/// `reading`'s frames from `subscription` on as an event stream's events, the reconnect hint
/// first.
pub(crate) fn frames_of(
    state: ServeState,
    reading: Reading,
    subscription: Subscription,
) -> impl Stream<Item = Result<SseFrame, Infallible>> + Send {
    let hint = SseFrame::default().retry(std::time::Duration::from_secs(3));
    futures::stream::once(async move { Ok(hint) })
        .chain(frames(state, reading, subscription).map(|frame| Ok(frame.into_axum())))
}

/// `reading`'s frames from `subscription` on, as the reader translates its events, a session's
/// record read as it is due. A gap the runtime tells the reader for falling behind, any but the one
/// that follows the snapshot of a reader resuming after an id, attaches it again after the last
/// event it was handed, as a reconnect would be.
pub(crate) fn frames(
    state: ServeState,
    reading: Reading,
    mut subscription: Subscription,
) -> impl Stream<Item = SseEvent> + Send {
    async_stream::stream! {
        let Reading { source, observer, mut reader, ends_with, holds_the_turn } = reading;
        // Where the reader stands before it is handed a numbered event: where it attached.
        let mut resume = observer.reads_from;
        // A gap that follows the snapshot of a reader resuming after an id says where its
        // position was lost, and is the client's to be told.
        let mut resumed = matches!(resume, ReadFrom::After(_));
        loop {
            let published = tokio::select! {
                biased;
                () = state.leaving.cancelled(), if ends_with.is_none() => break,
                published = subscription.next() => published,
            };
            let Some(published) = published else {
                break;
            };
            let behind = match &*published.event {
                Event::Attached(snapshot) => {
                    if resume == ReadFrom::Now {
                        resume = ReadFrom::After(snapshot.event);
                    }
                    false
                }
                Event::Gap { .. } => !std::mem::take(&mut resumed),
                _ => {
                    resumed = false;
                    false
                }
            };
            if let Event::Gap { missed } = &*published.event
                && behind
            {
                resume = reader.last_event().map_or(resume, ReadFrom::After);
                match ends_with.filter(|_| holds_the_turn) {
                    Some(turn) => reader.catches_up(resume, *missed, turn),
                    None => reader.reads_again(resume),
                }
                resumed = matches!(resume, ReadFrom::After(_));
                let again = Observer {
                    reads_from: resume,
                    ..observer.clone()
                };
                match source.attach(&state.runtime, again).await {
                    Ok(attached) => subscription = attached,
                    Err(error) => {
                        tracing::debug!("a reader that fell behind could not attach again: {error}");
                        // A turn's own stream says what one whose session closed under it says.
                        if ends_with.is_some() {
                            let closed = Published::to_one(Event::Closed(ClosedBecause::Released));
                            for out in reader.translate(&closed) {
                                if let Some(frame) = framed(&state, out).await {
                                    yield frame;
                                }
                            }
                        }
                        break;
                    }
                }
                continue;
            }
            let mut ended = matches!(&*published.event, Event::Closed(_));
            for out in reader.translate(&published) {
                let Some(frame) = framed(&state, out).await else {
                    continue;
                };
                ended |= ends_with.is_some_and(|turn| ends(&frame, turn));
                yield frame;
            }
            if ended {
                break;
            }
        }
    }
}

/// Whether `frame` is the end of `turn`.
fn ends(frame: &SseEvent, turn: Uuid) -> bool {
    frame.event_type.is_terminal()
        && frame
            .data
            .get("turn_id")
            .and_then(serde_json::Value::as_str)
            == Some(turn.to_string().as_str())
}

/// The frame `out` is: a session's record read as it is due, nothing when it cannot be read.
async fn framed(state: &ServeState, out: Out) -> Option<SseEvent> {
    match out {
        Out::Frame(frame) => Some(frame),
        Out::RecordDue(due) => record_frame(state, &due).await,
    }
}

/// A session's record as `due` says it, read now: none for one that cannot be read, which is gone
/// by then or whose row is not written.
async fn record_frame(state: &ServeState, due: &RecordDue) -> Option<SseEvent> {
    match state.runtime.catalog().show(due.session).await {
        Ok(listed) => due.frame(&listed),
        Err(error) => {
            tracing::debug!(
                "failed to read session {session}'s record for its frame: {error}",
                session = due.session
            );
            None
        }
    }
}

/// What the HTTP client of session `listed` declared it shows, as its row records it: a
/// sub-agent's are its root's, under which its parent's work runs.
pub(crate) async fn capabilities(state: &ServeState, listed: &Listed) -> SessionCapabilities {
    let mut row = listed.record.row.clone();
    for _ in 0..DEEPEST_SPAWN {
        let Some(current) = row else {
            return SessionCapabilities::default();
        };
        let Some(parent) = current.parent_id else {
            return capabilities_from_row(current.capabilities_json.as_deref());
        };
        row = match state.runtime.catalog().show(parent).await {
            Ok(parent) => parent.record.row,
            Err(error) => {
                tracing::debug!("failed to read the parent of a sub-agent's session: {error}");
                None
            }
        };
    }
    SessionCapabilities::default()
}

/// Where a reader resumes from: after the id its client last received, or everything held.
fn reads_from(last_event_id: Option<u64>) -> ReadFrom {
    last_event_id.map_or(ReadFrom::Held, |id| ReadFrom::After(EventId(id)))
}

pub(crate) async fn session_feed(
    State(state): State<ServeState>,
    scoped: scope::Scoped<scope::SessionsRead>,
    Path(id): Path<Uuid>,
    Query(query): Query<StreamQuery>,
    headers: HeaderMap,
) -> Result<Response, ProblemDetail> {
    // Attending is answering, so it takes the scope answering takes, before anything is read.
    if query.attend {
        scope::require(&scoped.principal, "sessions:w")?;
    }
    let reads_from = reads_from(last_event_id_of(&headers, query.last_event_id));
    let listed = state
        .runtime
        .catalog()
        .show(id)
        .await
        .map_err(|error| agent_build_problem(id, "failed to read session", error))?;
    let parent = listed.record.row.as_ref().and_then(|row| row.parent_id);
    let capabilities = capabilities(&state, &listed).await;
    // A reader keeps the session loaded when its token could have loaded it; a sub-agent's
    // residency is its parent's.
    let driver = scoped.principal.has_scope("sessions:w") && parent.is_none();
    let observer = Observer {
        reads_from,
        attends: query.attend.then_some(Some(APPROVAL_TIMEOUT)),
        elicits: (query.attend && capabilities.supports_elicitation)
            .then_some(ElicitationKinds::BOTH),
        // An attendee renders what it is sent, reasoning as it streams among it. A reader that
        // does not attend may hold the feed open and read whole blocks from the history: counted
        // as shown, it would cost every turn its retry for a duplicate it never sees.
        shows_reasoning: query.attend && capabilities.supports_reasoning_stream,
        keeps_loaded: driver,
        ..Observer::default()
    };
    let (source, attached) = if driver {
        let handle = state.runtime.session(id);
        let attached = handle.attach(observer.clone()).await;
        (Source::Handle(handle), attached)
    } else {
        let attached = state.runtime.observe(id, observer.clone()).await;
        (Source::Watched(id), attached)
    };
    let subscription = attached.map_err(|error| match error {
        // A sub-agent's that runs here may only be watched.
        MekaError::SessionNotDrivable(_) if parent.is_some() => subagent_feed_attended(id),
        // A sub-agent's that does not run here, its parent in the store or not: only its parent
        // opens it.
        MekaError::SessionNotDrivable(_) | MekaError::SubagentNotRunning(_) => {
            subagent_not_running(id, parent)
        }
        MekaError::SessionNotLoaded(_) => session_not_loaded(id),
        error => agent_build_problem(id, "failed to attach to session", error),
    })?;
    let reader = Reader::new(ReaderTerms {
        session: id,
        reads_from,
        reasoning: capabilities.supports_reasoning_stream,
        relay_provider_errors: state.config.relay_provider_errors,
        sub_agent: parent.is_some(),
        ring_holds_nothing: state.config.stream_replay_events == 0,
    });
    // An attending reader answers prompts and a reader that keeps the session loaded holds what
    // only a loader may, both of which `sessions:w` grants; the stream ends when the token stops
    // granting what it holds.
    let required: &'static [&'static str] = if query.attend || driver {
        &["sessions:r", "sessions:w"]
    } else {
        &["sessions:r"]
    };
    let revoked = state.auth.revoked(&scoped.principal, required);
    let reading = Reading {
        source,
        observer,
        reader,
        ends_with: None,
        holds_the_turn: false,
    };
    Ok(sse_response(
        frames_of(state, reading, subscription),
        revoked,
    ))
}

pub(crate) async fn server_feed(
    State(state): State<ServeState>,
    scoped: scope::Scoped<scope::SessionsRead>,
    Query(query): Query<ServerStreamQuery>,
    headers: HeaderMap,
) -> Result<Response, ProblemDetail> {
    let reads_from = reads_from(last_event_id_of(&headers, query.last_event_id));
    let revoked = state.auth.revoked(&scoped.principal, &["sessions:r"]);
    let stream = async_stream::stream! {
        yield Ok::<_, Infallible>(SseFrame::default().retry(std::time::Duration::from_secs(3)));
        let mut subscription = state.runtime.subscribe(reads_from);
        let mut feed = ServerFeed::new(state.config.relay_provider_errors);
        let mut last = None;
        let mut first = true;
        loop {
            let published = tokio::select! {
                biased;
                () = state.leaving.cancelled() => break,
                published = subscription.next() => published,
            };
            let Some(published) = published else {
                break;
            };
            // A gap past the first word is the reader falling behind: subscribed again after the
            // last event it was handed, as a reconnect would be.
            if matches!(&*published.event, ProcessEvent::Gap { .. }) && !first {
                subscription = state
                    .runtime
                    .subscribe(last.map_or(reads_from, ReadFrom::After));
                first = true;
                continue;
            }
            first = false;
            last = published.id.or(last);
            for out in feed.translate(&published) {
                if let Some(frame) = framed(&state, out).await {
                    yield Ok(frame.into_axum());
                }
            }
        }
    };
    Ok(sse_response(stream, revoked))
}

#[cfg(test)]
mod tests;
