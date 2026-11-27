//! `GET /v1/sessions/{id}/feed` and `GET /v1/feed`, and the stream every reader of
//! a session's events is served through, a turn's own among them: one observer and one
//! [`Reader`] a connection, attached again after the last event it was handed when it falls
//! behind, as a reconnect would be.

use std::convert::Infallible;

use axum::{
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::{
        IntoResponse, Response,
        sse::{Event as SseFrame, KeepAlive, Sse},
    },
};
use futures::{Stream, StreamExt as _};
use meka_base::{error::MekaError, frontend::APPROVAL_TIMEOUT};
use serde::Deserialize;
use uuid::Uuid;

use crate::{
    host::http::{
        errors::{ErrorKind, ProblemDetail},
        frames::{Out, Reader, ReaderTerms, RecordDue, ServerFeed},
        scope,
        sessions::{SessionCapabilities, agent_build_problem, capabilities_from_row},
        sse::{SseEvent, SseEventType},
        state::ServeState,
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

/// `GET /v1/sessions/{id}/feed`: the session's feed, every event of every turn.
///
/// Replays the events after `Last-Event-ID` from the feed's bounded ring, which spans turns, then
/// follows the live feed for as long as the connection is held. A client that rejoins after a turn
/// ended still learns how it ended from the replay.
///
/// The ring holds the latest `[serve] stream_replay_events` events within its byte budget, so a
/// client that was away longer than that is handed a `feed.gap` event saying its replay has a hole
/// rather than a transcript that silently skips.
///
/// A sub-agent's id names its own feed for as long as this process runs it: the same events a
/// session's feed carries, read-only, with `turn.started` naming the parent and its `agent_spawn`
/// call. Its prompts park on the parent's feed, so `attend` is refused here.
#[utoipa::path(
    get,
    path = "/v1/sessions/{id}/feed",
    tag = "turn",
    params(
        ("id" = Uuid, Path, description = "Session UUID"),
        ("Last-Event-ID" = Option<String>, Header, description = "Resume after this event id"),
        StreamQuery,
    ),
    responses(
        (status = 200, description = "SSE stream (text/event-stream)"),
        (status = 401, description = "Authorization missing or invalid", body = ProblemDetail),
        (status = 403, description = "Insufficient scope", body = ProblemDetail),
        (status = 404, description = "Session not found", body = ProblemDetail),
        (status = 409, description = "Another Meka process holds the session (`/errors/session-locked`), the token may only read and the session is not loaded (`/errors/session-not-loaded`), or the id names a sub-agent this process is not running (`/errors/subagent-not-running`)", body = ProblemDetail),
        (status = 422, description = "`attend` on a sub-agent's feed, which is read-only (`/errors/session-not-drivable`)", body = ProblemDetail),
        (status = 500, description = "Internal server error", body = ProblemDetail),
    ),
    security(("bearerAuth" = ["sessions:r"]))
)]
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

/// `GET /v1/feed`: the server feed, the listing's change feed across every session: each session's
/// record as it is created, changed and deleted, and the turns and prompts of root sessions.
#[utoipa::path(
    get,
    path = "/v1/feed",
    tag = "sessions",
    params(
        ServerStreamQuery,
        ("Last-Event-ID" = Option<u64>, Header, description = "Resume from this id; the ring replays what followed it"),
    ),
    responses(
        (status = 200, description = "Server-sent events: `session.created`, `session.updated`, `session.deleted`, the four turn lifecycle events and the two permission events, each naming its session", content_type = "text/event-stream"),
        (status = 401, description = "Authorization missing or invalid", body = ProblemDetail),
        (status = 403, description = "Insufficient scope", body = ProblemDetail),
        (status = 500, description = "Internal server error", body = ProblemDetail),
    ),
    security(("bearerAuth" = ["sessions:r"]))
)]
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

/// A hole in what a reader is handed: numbered events between its position and what the feed can
/// still send, which only the records can fill. Said as a `feed.gap` event, which is the reader's
/// and not the session's, so it is never numbered or kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Gap {
    /// How many numbered events the hole holds, when the feed can count them; `None` when the
    /// reader's position was never issued here, so nothing says how far back it stood.
    pub(crate) dropped: Option<u64>,
}

impl Gap {
    /// The `feed.gap` event for this hole, naming its session on a session's feed.
    pub(crate) fn event(self, session_id: Option<uuid::Uuid>) -> SseEvent {
        let mut data = serde_json::Map::new();
        if let Some(session_id) = session_id {
            data.insert("session_id".into(), session_id.to_string().into());
        }
        if let Some(dropped) = self.dropped {
            data.insert("dropped".into(), dropped.into());
        }
        SseEvent {
            id: None,
            event_type: SseEventType::FeedGap,
            data: serde_json::Value::Object(data),
        }
    }
}

#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub(crate) struct StreamQuery {
    /// Last event id the client received, for clients that cannot set a `Last-Event-ID` header
    /// (browser `EventSource` sets it automatically; `fetch`-based clients often cannot).
    /// The header wins when both are present.
    #[serde(default)]
    pub(crate) last_event_id: Option<u64>,
    /// Attend the session: show `approval.requested` events and answer them. While an attending
    /// reader is connected, a gated call on any turn parks for an answer instead of being refused
    /// without asking. Needs `sessions:w`, the scope that answers.
    #[serde(default)]
    pub(crate) attend: bool,
}

/// The 422 for `attend` on the feed of a sub-agent, `id`, which is read-only.
pub(crate) fn subagent_feed_attended(id: Uuid) -> ProblemDetail {
    ProblemDetail::new(
        ErrorKind::SessionNotDrivable,
        StatusCode::UNPROCESSABLE_ENTITY,
        format!(
            "session '{id}' is a sub-agent, whose prompts are answered on its parent's feed; read \
             this one without `attend`"
        ),
    )
    .with("session_id", id.to_string())
}

/// The 409 for the feed of a sub-agent, `id`, spawned by `parent`, that this process is not
/// running.
pub(crate) fn subagent_not_running(id: Uuid, parent: Option<Uuid>) -> ProblemDetail {
    ProblemDetail::new(
        ErrorKind::SubagentNotRunning,
        StatusCode::CONFLICT,
        format!(
            "{}, which is not running in this process; its feed exists while its parent runs it",
            meka_store::SpawnTerms { parent }.describe(id)
        ),
    )
    .with("session_id", id.to_string())
}

/// The 409 for the feed of session `id`, not loaded here, asked for by a token that may only read
/// it.
pub(crate) fn session_not_loaded(id: Uuid) -> ProblemDetail {
    ProblemDetail::new(
        ErrorKind::SessionNotLoaded,
        StatusCode::CONFLICT,
        "session is not loaded; a token with `sessions:w` loads it by attaching or by submitting a \
         turn",
    )
    .with("session_id", id.to_string())
}

/// The id a client resumes from: the `Last-Event-ID` header, or the query parameter for a
/// transport that cannot send one.
pub(crate) fn last_event_id_of(headers: &HeaderMap, query: Option<u64>) -> Option<u64> {
    headers
        .get("last-event-id")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok())
        .or(query)
}

/// An event stream as every SSE route answers with it: a keep-alive comment every twenty seconds
/// and the headers that keep a proxy from buffering it, ended once `revoked` resolves, when the
/// token it was opened under no longer grants every scope it reads under, which a serving of
/// `config.toml` can do while it is open.
pub(crate) fn sse_response(
    stream: impl Stream<Item = Result<axum::response::sse::Event, Infallible>> + Send + 'static,
    revoked: impl std::future::Future<Output = ()> + Send + 'static,
) -> Response {
    let sse = Sse::new(futures::StreamExt::take_until(stream, revoked)).keep_alive(
        KeepAlive::new()
            .interval(std::time::Duration::from_secs(20))
            .text("keep-alive"),
    );
    let mut response = sse.into_response();
    response.headers_mut().insert(
        "X-Accel-Buffering",
        axum::http::HeaderValue::from_static("no"),
    );
    response.headers_mut().insert(
        axum::http::header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-cache, no-transform"),
    );
    // No explicit `Connection: keep-alive`: it's forbidden on HTTP/2 (RFC 9113 §8.2.2)
    // and hyper sets it automatically on HTTP/1.1.
    response
}

/// Backlog, then the feed, live: this stream does not end with a turn.
///
/// A client that named a `Last-Event-ID` gets what it missed first. A turn in flight is announced
/// so the client can tell "my stream resumed" from "I am now watching something else"; with no
/// turn in flight, the most recent turn's terminal is handed over when the ring no longer holds
/// it, so a client that reconnects late still learns the outcome. Then the feed carries every
/// later turn, whoever starts it, until the client hangs up or the session leaves this process.
#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub(crate) struct ServerStreamQuery {
    /// The last event id received, for a client whose transport cannot send the
    /// `Last-Event-ID` header.
    #[serde(default)]
    pub(crate) last_event_id: Option<u64>,
}

#[cfg(test)]
mod tests;
