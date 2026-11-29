//! `POST /v1/sessions/{id}/turns` and `POST /v1/sessions/{id}/cancel`. A turn is parsed, keyed
//! and checked, then started on the session's handle in one of three
//! shapes: held and answered as JSON at its end, held and streamed, or detached and answered at
//! its admission.

use axum::{
    Json,
    body::Bytes,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use meka_base::{
    conversation::ContentBlock,
    error::MekaError,
    image::ImageSource,
    ports::{APPROVAL_TIMEOUT, NoticeView},
};
use meka_runtime::{
    catalog::Listed,
    event::{Event, ReadFrom, TurnEvent},
    handle::{NewTurn, Pending, SessionHandle, TurnAdmitted, TurnInput, TurnOrigin},
    observer::{ElicitationKinds, Observer, Subscription},
};
use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::{
    errors::{ErrorKind, ProblemDetail},
    feed::{Reading, Source, capabilities, frames_of, sse_response},
    frames::{HeldAnswer, Reader, ReaderTerms},
    idempotency::{IdempotencyTicket, LookupOutcome, hash_body},
    scope,
    sessions::{agent_build_problem, turn_in_flight_conflict},
    state::ServeState,
};

#[utoipa::path(
    post,
    path = "/v1/sessions/{id}/turns",
    operation_id = "submit_turn",
    tag = "turn",
    params(
        ("id" = Uuid, Path, description = "Session UUID"),
        ("Idempotency-Key" = Option<String>, Header, description = "Stripe-style replay key. Same key + same body returns the cached response; same key + different body returns 409."),
    ),
    request_body = TurnRequest,
    responses(
        (status = 200, description = "A held turn's response: the assembled turn (stream=false) or its live SSE stream (stream=true). The application/json schema applies only to the former.", body = TurnResponse),
        (status = 202, description = "A detached request's turn was admitted (detach=true, stream=false): the body is the turn record and `Location` names it under `/turns/{turn_id}`", body = meka_runtime::view::TurnView),
        (status = 401, description = "Authorization missing or invalid", body = ProblemDetail),
        (status = 403, description = "Insufficient scope", body = ProblemDetail),
        (status = 404, description = "Session not found", body = ProblemDetail),
        (status = 409, description = "A turn is already in flight (`/errors/turn-in-flight`), the Idempotency-Key was used with another body or is in flight on a concurrent request (`/errors/idempotency`), or another Meka process holds the session (`/errors/session-locked`)", body = ProblemDetail),
        (status = 413, description = "Request body exceeds `[serve] max_body_bytes`", body = ProblemDetail),
        (status = 422, description = "Invalid body, the id names a sub-agent's conversation, or the request still exceeds the profile's `max_request_bytes` after redaction. Read `type`: `/errors/invalid-body` is worth resending with a corrected payload, `/errors/request-too-large` with a smaller one or after `/compact`, `/errors/session-not-drivable` never is", body = ProblemDetail),
        (status = 429, description = "Concurrency limit reached or idempotency-key cache full", body = ProblemDetail),
        (status = 500, description = "Internal server error", body = ProblemDetail),
        (status = 502, description = "The provider rejected or failed this turn. Read `type`: `/errors/provider-unavailable` was classified as transient and is worth resending after a pause, `/errors/provider` is the catch-all for everything else and usually needs the account or endpoint fixed, and `/errors/context-overflow` needs the conversation shortened first", body = ProblemDetail),
        (status = 503, description = "An MCP server marked `required` was not connected, so the turn never started, with `stream: true` as without it (`/errors/mcp-unavailable`); or the server is shutting down (`/errors/shutting-down`)", body = ProblemDetail),
    ),
    security(("bearerAuth" = ["sessions:w"]))
)]
pub(crate) async fn submit(
    State(state): State<ServeState>,
    scope::Scoped { principal, .. }: scope::Scoped<scope::SessionsWrite>,
    Path(session_id): Path<Uuid>,
    headers: HeaderMap,
    raw_body: Bytes,
) -> Result<Response, ProblemDetail> {
    let idempotency_key = idempotency_header(&headers)?;
    let body: TurnRequest = serde_json::from_slice(&raw_body)
        .map_err(|error| ProblemDetail::invalid_body("turn", error))?;
    // A held stream has no envelope to replay, so its key is not looked up; a detached request's
    // envelope is its 202, in either encoding.
    let cacheable_key = if body.stream && !body.detach {
        None
    } else {
        idempotency_key
    };
    let ticket = match cacheable_key.as_deref() {
        Some(key) => match look_up_key(
            &state.idempotency,
            &principal.token_id,
            &session_id.to_string(),
            key,
            &hash_body(&raw_body),
        )
        .await?
        {
            KeyLookup::Replay(response) => return Ok(response),
            KeyLookup::Ticket(ticket) => Some(ticket),
        },
        None => None,
    };
    let invocation = match body.options.skill.as_deref() {
        Some(name) => Some(skill_invocation(&state, name, body.message.clone()).await?),
        None => None,
    };
    let listed = shown(&state, session_id).await?;
    let images = turn_images(
        &state,
        session_id,
        &body.images,
        listed.record.profile.reads_images,
    )
    .await?;
    let relay = state.config.relay_provider_errors;
    let input = match invocation {
        Some(invocation) => TurnInput::sent(vec![invocation], images),
        None => TurnInput::words(body.message, images),
    }
    .map_err(|error| ProblemDetail::for_error(&error, relay))?;
    #[cfg(any(debug_assertions, feature = "mock-provider"))]
    hold_before_admission(state.turn_hold.as_deref()).await;
    // Asked again after the wait: the session may have moved onto a profile that reads no images
    // meanwhile. The engine's own admission refuses them too, in its words.
    let listed = if body.images.is_empty() {
        listed
    } else {
        let listed = shown(&state, session_id).await?;
        refuse_images_without_vision(body.images.len(), listed.record.profile.reads_images)?;
        listed
    };
    let new = NewTurn {
        input,
        origin: TurnOrigin::Person,
        if_unanswered: body.options.unanswered_message,
        held: !body.detach,
    };
    let handle = state.runtime.session(session_id);
    let turn = Turn {
        state: &state,
        session_id,
        handle,
        new,
        ticket,
    };
    match (body.stream, body.detach) {
        (false, false) => turn.held().await,
        (false, true) => turn.detached().await,
        (true, _) => {
            let revoked = state.auth.revoked(&principal, &["sessions:w"]);
            turn.streamed(&listed, revoked).await
        }
    }
}

/// A turn admitted to be started, and what its request is answered by.
struct Turn<'a> {
    state: &'a ServeState,
    session_id: Uuid,
    handle: SessionHandle,
    new: NewTurn,
    ticket: Option<IdempotencyTicket>,
}

impl Turn<'_> {
    /// Held and answered as JSON at its end. The request is the turn's presence while it waits,
    /// and a reader that holds no turn reads it to its end on a task of its own, so a client that
    /// hung up still has the whole answer committed against its key.
    async fn held(self) -> Result<Response, ProblemDetail> {
        let Self {
            state,
            session_id,
            handle,
            new,
            ticket,
        } = self;
        let mut presence = attach(state, session_id, &handle, Observer::default()).await?;
        let reader = attach(state, session_id, &handle, Observer {
            holds_no_turn: true,
            misses_nothing: true,
            ..Observer::default()
        })
        .await?;
        // Handed to the task with the start's answer, no await between: a client that hangs up
        // during the admission leaves the key to the task, which commits it with the turn.
        let admitted = handle.start(new);
        let (answered, answer) = oneshot::channel();
        tokio::spawn(answer_held(
            state.clone(),
            reader,
            session_id,
            admitted,
            ticket,
            answered,
        ));
        tokio::pin!(answer);
        let mut present = true;
        loop {
            tokio::select! {
                answered = &mut answer => {
                    return match answered {
                        Ok(response) => response.map(IntoResponse::into_response),
                        Err(_) => Err(ProblemDetail::internal_sanitized(
                            "failed to answer the turn",
                            "its reader ended without an answer",
                        )
                        .with("session_id", session_id.to_string())),
                    };
                }
                // Read only to be kept up with: a presence left unread would fall behind, and the
                // turn be stopped for it.
                published = presence.next(), if present => present = published.is_some(),
            }
        }
    }

    /// Detached and answered at its admission, the key committed with the answer: the turn runs
    /// on for the session whoever reads it.
    async fn detached(self) -> Result<Response, ProblemDetail> {
        let Self {
            state,
            session_id,
            handle,
            new,
            ticket,
        } = self;
        let started = start_detached(state, session_id, &handle, new, ticket).await?;
        let record = started.record.map_err(|error| {
            ProblemDetail::internal_sanitized("failed to read the admitted turn", error)
                .with("session_id", session_id.to_string())
        })?;
        Ok(accepted_response(session_id, &record))
    }

    /// Streamed from its admission: held, the stream is the turn's presence and ends with it;
    /// detached, it is a reader the turn does not wait for, its key committed at the admission.
    async fn streamed(
        self,
        listed: &Listed,
        revoked: impl std::future::Future<Output = ()> + Send + 'static,
    ) -> Result<Response, ProblemDetail> {
        let Self {
            state,
            session_id,
            handle,
            new,
            ticket,
        } = self;
        let shows = capabilities(state, listed).await;
        // The response renders the turn, and answers its prompts when the session said its
        // streaming client does.
        let observer = Observer {
            attends: shows
                .supports_permission_prompts
                .then_some(Some(APPROVAL_TIMEOUT)),
            elicits: (shows.supports_permission_prompts && shows.supports_elicitation)
                .then_some(ElicitationKinds::BOTH),
            shows_reasoning: shows.supports_reasoning_stream,
            ..Observer::default()
        };
        let subscription = attach(state, session_id, &handle, observer.clone()).await?;
        let held = new.held;
        let turn = if held {
            start(state, session_id, &handle, new).await?
        } else {
            let started = start_detached(state, session_id, &handle, new, ticket).await?;
            if let Err(error) = &started.record {
                tracing::warn!(
                    "failed to read turn {turn}'s record, so its key is not committed: {error}",
                    turn = started.turn
                );
            }
            started.turn
        };
        let reader = Reader::new(ReaderTerms {
            session: session_id,
            reads_from: ReadFrom::Now,
            reasoning: shows.supports_reasoning_stream,
            relay_provider_errors: state.config.relay_provider_errors,
            sub_agent: false,
            ring_holds_nothing: state.config.stream_replay_events == 0,
        });
        let reading = Reading {
            source: Source::Handle(handle),
            observer,
            reader,
            ends_with: Some(turn),
            holds_the_turn: held,
        };
        Ok(sse_response(
            frames_of(state.clone(), reading, subscription),
            revoked,
        ))
    }
}

/// Attach `observer` to session `session_id` through `handle`, which opens it when it is not
/// resident here.
async fn attach(
    state: &ServeState,
    session_id: Uuid,
    handle: &SessionHandle,
    observer: Observer,
) -> Result<Subscription, ProblemDetail> {
    handle
        .attach(observer)
        .await
        .map_err(|error| refused(state, session_id, error))
}

/// Start `new` on session `session_id`, answered with the turn's id once the session and the
/// engine have admitted it.
async fn start(
    state: &ServeState,
    session_id: Uuid,
    handle: &SessionHandle,
    new: NewTurn,
) -> Result<Uuid, ProblemDetail> {
    handle
        .start(new)
        .await
        .map(|admitted| admitted.turn_id)
        .map_err(|error| refused(state, session_id, error))
}

/// A detached turn as its admission answered it: its id, and its record as admitted unless the
/// record could not be read, in which case its key was not committed.
struct DetachedStart {
    turn: Uuid,
    record: Result<meka_base::turn::TurnRecord, MekaError>,
}

/// Start `new`, a detached turn, on session `session_id` through `handle`, and wait for its
/// admission. The start and the key go to a task in one step, with no await between, and the
/// task commits the key with the turn's record: a client that hangs up once the start is sent
/// drops only this wait, so its retry is answered the admission its turn was given.
async fn start_detached(
    state: &ServeState,
    session_id: Uuid,
    handle: &SessionHandle,
    new: NewTurn,
    ticket: Option<IdempotencyTicket>,
) -> Result<DetachedStart, ProblemDetail> {
    let admitted = handle.start(new);
    #[cfg(any(debug_assertions, feature = "mock-provider"))]
    mark_the_start(state.turn_hold.as_deref());
    let (answered, answer) = oneshot::channel();
    let answering = answer_detached(state.clone(), session_id, admitted, ticket, answered);
    tokio::spawn(answering);
    answer.await.unwrap_or_else(|_| {
        Err(ProblemDetail::internal_sanitized(
            "failed to answer the turn",
            "its admission ended without an answer",
        )
        .with("session_id", session_id.to_string()))
    })
}

/// Wait for a detached turn's admission, read its record and commit the key with it, then hand
/// both to the request when the request is still there to take them. A turn refused at its
/// admission ran nothing: its refusal is handed back, and the key rolls back with the ticket
/// dropped, as it does when the record cannot be read.
async fn answer_detached(
    state: ServeState,
    session_id: Uuid,
    admitted: Pending<TurnAdmitted>,
    ticket: Option<IdempotencyTicket>,
    answered: oneshot::Sender<Result<DetachedStart, ProblemDetail>>,
) {
    let started = match admitted.await {
        Ok(admitted) => {
            let turn = admitted.turn_id;
            let record = state.runtime.catalog().turn(session_id, turn).await;
            match &record {
                Ok(record) => commit_accepted(ticket, record).await,
                Err(_) => drop(ticket),
            }
            Ok(DetachedStart { turn, record })
        }
        Err(error) => {
            drop(ticket);
            Err(refused(&state, session_id, error))
        }
    };
    if answered.send(started).is_err() {
        tracing::debug!("a detached turn was answered after its client hung up");
    }
}

/// Wait for the turn's admission, then read `reader` to the end of the turn, gathering its answer,
/// commit the key with it, and hand it to the request when the request is still there to take it.
/// A turn refused at its admission ran nothing: its refusal is handed back, and the key rolls back
/// with the ticket dropped.
async fn answer_held(
    state: ServeState,
    mut reader: Subscription,
    session_id: Uuid,
    admitted: Pending<TurnAdmitted>,
    ticket: Option<IdempotencyTicket>,
    answered: oneshot::Sender<Result<Json<TurnResponse>, ProblemDetail>>,
) {
    let turn = match admitted.await {
        Ok(admitted) => admitted.turn_id,
        Err(error) => {
            if answered
                .send(Err(refused(&state, session_id, error)))
                .is_err()
            {
                tracing::debug!("a turn was refused after its client hung up");
            }
            return;
        }
    };
    let mut answer = HeldAnswer::new(session_id, turn, state.config.relay_provider_errors);
    let mut failure = None;
    let response = loop {
        let Some(published) = reader.next().await else {
            // The session's task died under the turn: an internal error, as a panic is answered.
            tracing::error!("session {session_id}'s events ended before turn {turn} did");
            break Err(ProblemDetail::new(
                ErrorKind::Internal,
                StatusCode::INTERNAL_SERVER_ERROR,
                "turn task panicked",
            )
            .with("session_id", session_id.to_string()));
        };
        if let Event::Turn(TurnEvent::Ended(closing)) = &*published.event
            && closing.turn_id == turn
        {
            failure.clone_from(&closing.failure);
        }
        if let Some(response) = answer.read(&published.event) {
            break response.map(Json);
        }
    };
    // Here, so a client that hung up still has its outcome recorded against the key.
    commit_idempotency(ticket, session_id, &response, failure.as_deref()).await;
    if answered.send(response).is_err() {
        tracing::debug!("turn {turn} ended after its client hung up");
    }
}

/// Session `session_id` as the catalog shows it, refused as the session's own refusal.
async fn shown(state: &ServeState, session_id: Uuid) -> Result<Listed, ProblemDetail> {
    state
        .runtime
        .catalog()
        .show(session_id)
        .await
        .map_err(|error| refused(state, session_id, error))
}

/// What a turn on session `session_id` is refused with, for `error`: busy and the cap in this
/// route's words, the rest as every session's refusal.
fn refused(state: &ServeState, session_id: Uuid, error: MekaError) -> ProblemDetail {
    match error {
        MekaError::TurnInFlight { .. } => turn_in_flight_conflict(session_id, "run a turn"),
        MekaError::TooManyTurns { retry_after } => at_the_cap(state, retry_after),
        MekaError::EmptyPrompt => {
            ProblemDetail::for_error(&error, state.config.relay_provider_errors)
        }
        error => agent_build_problem(session_id, "failed to run the turn", error),
    }
}

/// The 429 for a turn refused at the process's cap, told to ask again after `retry_after`.
pub(crate) fn at_the_cap(state: &ServeState, retry_after: std::time::Duration) -> ProblemDetail {
    ProblemDetail::new(
        ErrorKind::ConcurrencyLimit,
        StatusCode::TOO_MANY_REQUESTS,
        format!(
            "process-wide concurrent-turn limit of {cap} reached; retry shortly",
            cap = state.config.max_concurrent_turns.unwrap_or_default()
        ),
    )
    .with_retry_after(u32::try_from(retry_after.as_secs()).unwrap_or(u32::MAX))
}

/// The invocation of the installed skill `name` a turn opens on, `directive` its words, as the
/// skills door finds it: an unknown or unreadable skill a 422 naming why, and a
/// body that cannot be read a 500 whose reason is the operator's to read in the log.
async fn skill_invocation(
    state: &ServeState,
    name: &str,
    directive: String,
) -> Result<ContentBlock, ProblemDetail> {
    let skills = state.runtime.skills();
    let refused = |sentence: String| {
        ProblemDetail::new(
            ErrorKind::InvalidBody,
            StatusCode::UNPROCESSABLE_ENTITY,
            sentence,
        )
    };
    // With skills off no session is offered one, and none is found.
    if !skills.is_enabled() {
        return Err(refused(meka_base::text::no_entry_named("skill", name)));
    }
    let installed = skills.list().await;
    if installed.find(name).is_none() {
        return Err(refused(installed.unavailable(name)));
    }
    let body = skills.body(name).await.map_err(|error| {
        ProblemDetail::internal_sanitized(&format!("failed to load skill '{name}'"), error)
    })?;
    Ok(meka_base::skills::invocation(name, directive, body))
}

/// The request's `images` as the turn carries them, in their order: uploads decoded, and a hash
/// answered with the bytes the session's history holds under it.
async fn turn_images(
    state: &ServeState,
    session_id: Uuid,
    images: &[ImageInput],
    vision: bool,
) -> Result<Vec<ImageSource>, ProblemDetail> {
    let pending = decode_turn_images(images, vision).await?;
    let mut resolved = Vec::with_capacity(pending.len());
    for (index, image) in pending.into_iter().enumerate() {
        resolved.push(match image {
            PendingImage::Decoded(source) => source,
            PendingImage::Stored { hash } => {
                match state.runtime.catalog().blob(session_id, &hash).await {
                    Ok(blob) => stored_source(blob.media_type, &blob.bytes),
                    Err(MekaError::BlobNotFound { .. }) => {
                        return Err(invalid_image(
                            index,
                            "names a hash this session holds no image for",
                        ));
                    }
                    Err(error) => {
                        return Err(ProblemDetail::internal_sanitized(
                            "failed to load an image",
                            error,
                        ));
                    }
                }
            }
        });
    }
    Ok(resolved)
}

/// `POST /v1/sessions/{id}/cancel`: interrupt the in-flight turn (if any) by firing the
/// session's cancellation token. Always returns 204 even if no turn is in flight (the
/// operation is idempotent and absence is observationally indistinguishable from a turn that
/// finished microseconds before the cancel arrived).
#[utoipa::path(
    post,
    path = "/v1/sessions/{id}/cancel",
    operation_id = "cancel_turn",
    tag = "turn",
    params(("id" = Uuid, Path, description = "Session UUID")),
    request_body(content = CancelRequest, description = "Optional: the turn to cancel"),
    responses(
        (status = 204, description = "Cancellation token fired (idempotent)"),
        (status = 409, description = "The named turn is not the one in flight", body = ProblemDetail),
        (status = 401, description = "Authorization missing or invalid", body = ProblemDetail),
        (status = 403, description = "Insufficient scope", body = ProblemDetail),
        (status = 500, description = "Internal server error", body = ProblemDetail),
    ),
    security(("bearerAuth" = ["sessions:w"]))
)]
pub(crate) async fn cancel(
    State(state): State<ServeState>,
    _scoped: scope::Scoped<scope::SessionsWrite>,
    Path(session_id): Path<Uuid>,
    raw_body: Bytes,
) -> Result<StatusCode, ProblemDetail> {
    // An empty body cancels whatever runs; a body names the turn a client watched, so the fire or
    // the inbox turn that replaced it is not stopped.
    let turn_id = if raw_body.is_empty() {
        None
    } else {
        serde_json::from_slice::<CancelRequest>(&raw_body)
            .map_err(|error| ProblemDetail::invalid_body("cancel", error))?
            .turn_id
    };
    match state.runtime.catalog().stop(session_id, turn_id).await {
        // Whether or not anything ran: a cancel is idempotent.
        Ok(_) => Ok(StatusCode::NO_CONTENT),
        Err(MekaError::TurnMismatch { named, running }) => {
            Err(turn_mismatch(session_id, named, Some(running)))
        }
        Err(error) => Err(agent_build_problem(
            session_id,
            "failed to cancel the turn",
            error,
        )),
    }
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct TurnRequest {
    pub(crate) message: String,
    /// Image attachments for this turn, beside `message` rather than among `options` because they
    /// are content, not a per-turn setting. Requires the session's profile to have vision enabled.
    #[serde(default)]
    pub(crate) images: Vec<ImageInput>,
    /// `false` (default) → a JSON response. `true` → SSE.
    #[serde(default)]
    pub(crate) stream: bool,
    /// `false` (default): this request holds the turn, so the response ends with it and the turn
    /// is stopped once nobody has been listening for `[serve] stream_reattach_grace`. `true`: the
    /// request is only the trigger, and the turn runs for the session whether or not anybody
    /// reads; a JSON response is then a `202` at admission, and an SSE response streams from
    /// admission and can be dropped without effect on the turn.
    #[serde(default)]
    pub(crate) detach: bool,
    /// Per-turn knobs. See [`TurnOptions`]. Omitting the field is the same as `{}`.
    #[serde(default)]
    pub(crate) options: TurnOptions,
}

/// One image attachment: the bytes inline, or a reference to an image the session's history
/// holds. Bytes are base64 rather than a path or URL because the API is a network surface:
/// `[serve].bind` may be non-loopback, so the caller generally shares no filesystem with the agent
/// and cannot name a file for it to read. A reference is the `hash` an image block of
/// `GET /v1/sessions/{id}/history` carries, so a client sends an image again, after an edit or a
/// rewind, without fetching and uploading its bytes.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ImageInput {
    /// Declared MIME type, e.g. `image/png`, beside `data`. Used as the primary format hint; the
    /// payload's magic bytes win if this doesn't name a supported format. Refused beside `hash`,
    /// whose media type is the stored one.
    #[serde(default)]
    pub(crate) media_type: Option<String>,
    /// Base64-encoded image bytes (standard alphabet, padding required).
    #[serde(default)]
    pub(crate) data: Option<String>,
    /// The hash of an image the session's history holds, whose stored bytes are attached.
    #[serde(default)]
    pub(crate) hash: Option<String>,
}

/// Per-turn options. `#[serde(deny_unknown_fields)]` here (and only here) so a typo in
/// `option.skil` surfaces as a 422 rather than being silently dropped.
#[derive(Debug, Deserialize, ToSchema, Default)]
#[serde(deny_unknown_fields)]
pub(crate) struct TurnOptions {
    /// Optional installed-skill name. When set, `message` is combined with the skill's body (user
    /// text first, then the skill body) before the agent runs, matching `/skill <name> <prompt>`
    /// on the screen and the `--skill` CLI flag. An unknown skill is a 422.
    #[serde(default)]
    pub(crate) skill: Option<String>,
    /// What becomes of `message` if the turn ends, failed or canceled, before anything from the
    /// model reached the conversation. `keep` (default) leaves it in place, as the screen does for
    /// a prompt whose turn failed; `withdraw` takes it back, for a client that will resend it.
    /// Once a partial answer or a tool call is in the conversation, the message stays
    /// regardless.
    #[serde(default)]
    #[schema(value_type = String)]
    pub(crate) unanswered_message: meka_base::conversation::PromptRetention,
}

/// A turn a request held to its end: its record, what it wrote, and what Meka said about it.
#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct TurnResponse {
    #[serde(flatten)]
    pub(crate) record: meka_runtime::view::TurnView,
    /// The model's words when `stop_reason` is `refusal` and it wrote any: its refusal, else the
    /// text it wrote before the stop; omitted otherwise. Mirrors the `refusal_text` field on the
    /// streaming `turn.finished` event, so blocking and streaming clients share the same shape.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) refusal_text: Option<String>,
    /// What the turn wrote, as `GET /v1/sessions/{id}/history` lists it: the message it opened
    /// with, the assistant's messages and the tool results that answered their calls, and a
    /// compaction where one ran.
    pub(crate) messages: Vec<crate::messages::HistoryItem>,
    pub(crate) notices: Vec<NoticeView>,
}

#[derive(Debug, Serialize, Default, ToSchema)]
pub(crate) struct UsageView {
    pub(crate) input_tokens: u64,
    pub(crate) output_tokens: u64,
    pub(crate) cache_creation_input_tokens: u64,
    pub(crate) cache_read_input_tokens: u64,
}

/// What a request's `Idempotency-Key` decides before anything runs: a replay of the answer it was
/// given, or the ticket its answer is committed with; refused while the key is in flight, used with
/// another body, or past what the cache holds for the token.
pub(crate) enum KeyLookup {
    Replay(Response),
    Ticket(crate::idempotency::IdempotencyTicket),
}

/// Look `key` up for `token_id` under `scope`, the body hashing to `body_hash`, and mark it in
/// flight on a miss: concurrent same-keyed requests see it in flight and are refused.
pub(crate) async fn look_up_key(
    cache: &crate::idempotency::IdempotencyCache,
    token_id: &str,
    scope: &str,
    key: &str,
    body_hash: &[u8; 32],
) -> Result<KeyLookup, ProblemDetail> {
    match cache.lookup_and_mark(token_id, scope, key, body_hash).await {
        LookupOutcome::Hit(entry) => {
            tracing::debug!(
                "idempotency hit: token={token} key={key} bytes={bytes}",
                token = token_id,
                bytes = entry.body.len()
            );
            Ok(KeyLookup::Replay(cached_response_into_axum(entry)))
        }
        LookupOutcome::Conflict => Err(ProblemDetail::new(
            ErrorKind::Idempotency,
            StatusCode::CONFLICT,
            "Idempotency-Key was used with a different request body; a replay must be \
                 byte-identical",
        )),
        LookupOutcome::InFlight => Err(ProblemDetail::new(
            ErrorKind::Idempotency,
            StatusCode::CONFLICT,
            "Idempotency-Key is in flight on a concurrent request; retry after it \
                 completes",
        )),
        LookupOutcome::CapExceeded => {
            let mut problem = ProblemDetail::new(
                ErrorKind::Idempotency,
                StatusCode::TOO_MANY_REQUESTS,
                "per-token idempotency-key cache is full; retry once in-flight requests \
                 complete",
            )
            .with_retry_after(60);
            // Override the generic "conflict" title: this is cache pressure, not a
            // body-mismatch conflict.
            problem.title = "Idempotency-Key cache capacity exceeded".to_string();
            Err(problem)
        }
        LookupOutcome::Miss(ticket) => Ok(KeyLookup::Ticket(ticket)),
    }
}

/// The refusal for attachments on a session whose profile does not accept them. Asked twice of a
/// turn that carries any: of the entry resolved before the decode, so a text-only profile is
/// refused without decoding anything, and of the entry admitted after it, which may run on
/// another profile by then (the session evicted and moved with `PATCH` in between), so what the
/// decode was told is never the last word on what the model is sent.
pub(crate) fn refuse_images_without_vision(
    images: usize,
    vision: bool,
) -> Result<(), ProblemDetail> {
    if images > 0 && !vision {
        return Err(ProblemDetail::new(
            ErrorKind::InvalidBody,
            StatusCode::UNPROCESSABLE_ENTITY,
            "image attachments require a profile with vision enabled; set `vision = true` under \
             `[profiles.<name>]`",
        ));
    }
    Ok(())
}

/// A test's hand on the gap between a turn's validation and its admission. Only where the mock
/// provider exists, and only when `MEKA_MOCK_TURN_HOLD` named a path: the handler marks that it
/// has reached the gap by creating that path with `.waiting` appended, then waits until the path
/// itself exists. A test can then act on the session (delete it, let the idle sweep evict it)
/// while a turn stands in exactly this window, which no amount of image decoding can guarantee in
/// a build where decoding is fast. Bounded, so a test that never releases the hold fails on its
/// own clock rather than hanging the server.
#[cfg(any(debug_assertions, feature = "mock-provider"))]
pub(crate) async fn hold_before_admission(hold: Option<&std::path::Path>) {
    let Some(path) = hold else {
        return;
    };
    if let Err(error) = tokio::fs::write(path.with_extension("waiting"), b"").await {
        tracing::warn!("MEKA_MOCK_TURN_HOLD: failed to mark the hold: {error}");
    }
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
    while !path.exists() && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

/// A test's sight of a detached turn's start, where `MEKA_MOCK_TURN_HOLD` named a path: the path
/// with `.started` appended is created between the start and its admission, with no await
/// between it and the start, so a client that hangs up once it sees it hangs up on a turn already
/// started, which no reading of the server from outside can say, since the session shows a turn
/// only once the engine has admitted it.
#[cfg(any(debug_assertions, feature = "mock-provider"))]
fn mark_the_start(hold: Option<&std::path::Path>) {
    let Some(path) = hold else {
        return;
    };
    if let Err(error) = std::fs::write(path.with_extension("started"), b"") {
        tracing::warn!("MEKA_MOCK_TURN_HOLD: failed to mark the start: {error}");
    }
}

/// Record a finished blocking turn against its `Idempotency-Key`, if it had one.
///
/// Caches success (2xx) and client-error (4xx) envelopes. Server-side errors (5xx) and
/// `TurnInFlight` are skipped: a transient provider 502 would otherwise be replayed for the full
/// 24h TTL, defeating the point of an idempotent retry; `TurnInFlight` means the turn was never
/// attempted at all; and `TurnCanceled` means it was interrupted, which is a fact about one
/// attempt rather than about the request. Caching that one pinned "canceled" as the answer for the
/// next 24 hours, so the retry the cancellation invites could never run. A spent login, which
/// `failure` names, is a fact about the account that the login its 422 asks for changes, so the
/// retry after that login has to run, as the retry after the reload an account renamed or removed
/// while in use asks for does. In all four cases the ticket's `Drop` clears the `Pending` entry so
/// a retry re-executes.
pub(crate) async fn commit_idempotency(
    ticket: Option<crate::idempotency::IdempotencyTicket>,
    session_id: Uuid,
    response: &Result<Json<TurnResponse>, ProblemDetail>,
    failure: Option<&meka_base::error::MekaError>,
) {
    let Some(ticket) = ticket else {
        return;
    };
    let skip_cache = matches!(
        failure,
        Some(
            meka_base::error::MekaError::AccountLoginSpent { .. }
                | meka_base::error::MekaError::AccountCredentialGone { .. }
        )
    ) || matches!(
        response,
        Err(problem) if problem.status >= 500
            || problem.is(ErrorKind::TurnInFlight)
            || problem.is(ErrorKind::TurnCanceled)
    );
    if skip_cache {
        tracing::debug!(
            session_id = %session_id,
            "not caching this turn against its Idempotency-Key; a retry will re-execute"
        );
        return;
    }
    let (status, bytes) = match response {
        Ok(json) => (StatusCode::OK, serde_json::to_vec(&json.0)),
        Err(problem) => (
            StatusCode::from_u16(problem.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
            serde_json::to_vec(problem),
        ),
    };
    if let Ok(bytes) = bytes {
        ticket.commit(status.as_u16(), bytes).await;
    }
    // If serialization failed (extraordinarily unlikely; TurnResponse / ProblemDetail are both
    // pure-data serde types), drop the ticket without commit so the Pending entry is removed and
    // clients can retry instead of hitting a permanent 409.
}

/// What one entry of `images` asks for, once its shape is checked: bytes to decode, or an image
/// the session already holds.
enum ImageEntry {
    Upload { media_type: String, data: String },
    Reference { hash: String },
}

/// An entry is bytes with their media type, or a hash, and nothing else: the two forms the API
/// speaks, told apart by which fields are present so a refusal names what is wrong rather than
/// that nothing matched.
fn classify_image(index: usize, input: &ImageInput) -> Result<ImageEntry, ProblemDetail> {
    match (&input.media_type, &input.data, &input.hash) {
        (Some(media_type), Some(data), None) => Ok(ImageEntry::Upload {
            media_type: media_type.clone(),
            data: data.clone(),
        }),
        (None, None, Some(hash)) => Ok(ImageEntry::Reference { hash: hash.clone() }),
        (Some(_), None, Some(_)) => Err(invalid_image(
            index,
            "names a `hash`, which carries its own `media_type`",
        )),
        _ => Err(invalid_image(
            index,
            "is a `media_type` with `data`, or a `hash`",
        )),
    }
}

/// The 422 every bad entry of `images` answers with, naming the offender so a client sending
/// several attachments knows which one to fix.
pub(crate) fn invalid_image(index: usize, what: &str) -> ProblemDetail {
    ProblemDetail::new(
        ErrorKind::InvalidBody,
        StatusCode::UNPROCESSABLE_ENTITY,
        format!("`images[{index}]` {what}"),
    )
}

/// One entry after the blocking work, waiting only on the store.
pub(crate) enum PendingImage {
    Decoded(meka_base::image::ImageSource),
    Stored { hash: String },
}

/// The request's `images` in their order, each upload decoded and each hash left for its session's
/// store to answer. What was sent is refused as a 422 (an image for a profile without vision, an
/// entry of neither shape, an upload that does not decode); a decoding task that ends abnormally
/// is a 500. The uploads are decoded on a blocking thread: verifying a multi-megapixel attachment
/// is tens of milliseconds of pure CPU, which on the async runtime's threads would stall every
/// other task on the worker, so one client posting a screenshot would stall an unrelated session's
/// stream.
pub(crate) async fn decode_turn_images(
    images: &[ImageInput],
    vision: bool,
) -> Result<Vec<PendingImage>, ProblemDetail> {
    if images.is_empty() {
        return Ok(Vec::new());
    }
    refuse_images_without_vision(images.len(), vision)?;
    let entries = images
        .iter()
        .enumerate()
        .map(|(index, input)| classify_image(index, input))
        .collect::<Result<Vec<_>, _>>()?;
    let pending = tokio::task::spawn_blocking(move || {
        entries
            .into_iter()
            .enumerate()
            .map(|(index, entry)| match entry {
                ImageEntry::Upload { media_type, data } => {
                    meka_base::image::decode_base64_image(&data, &media_type)
                        .map(PendingImage::Decoded)
                        .map_err(|message| invalid_image(index, &format!("is invalid: {message}")))
                }
                ImageEntry::Reference { hash } => Ok(PendingImage::Stored { hash }),
            })
            .collect::<Result<Vec<_>, _>>()
    })
    .await
    .map_err(|error| {
        ProblemDetail::new(
            ErrorKind::Internal,
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("failed to decode the images: {error}"),
        )
    })??;
    Ok(pending)
}

/// A stored image's bytes as the inline form a turn carries.
pub(crate) fn stored_source(media_type: String, bytes: &[u8]) -> meka_base::image::ImageSource {
    use base64::Engine as _;
    meka_base::image::ImageSource::Base64 {
        media_type,
        data: base64::engine::general_purpose::STANDARD.encode(bytes),
    }
}

/// Extract the `Idempotency-Key` header, validating that it isn't empty and stays within
/// reasonable size bounds. Returns `Ok(None)` when the header is absent.
///
/// All validation failures map to 422 `invalid-body` so the status code is consistent with the
/// body-parse error path and matches the spec's error-catalog table for `invalid-body`.
pub(crate) fn idempotency_header(headers: &HeaderMap) -> Result<Option<String>, ProblemDetail> {
    let Some(value) = headers.get("idempotency-key") else {
        return Ok(None);
    };
    let value = value.to_str().map_err(|_| {
        ProblemDetail::new(
            ErrorKind::InvalidBody,
            StatusCode::UNPROCESSABLE_ENTITY,
            "Idempotency-Key header must be ASCII",
        )
    })?;
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(ProblemDetail::new(
            ErrorKind::InvalidBody,
            StatusCode::UNPROCESSABLE_ENTITY,
            "Idempotency-Key header must not be empty",
        ));
    }
    if trimmed.len() > 255 {
        return Err(ProblemDetail::new(
            ErrorKind::InvalidBody,
            StatusCode::UNPROCESSABLE_ENTITY,
            "Idempotency-Key header is too long (max 255 chars)",
        ));
    }
    Ok(Some(trimmed.to_string()))
}

/// Re-build an `axum::Response` from a [`crate::idempotency::CachedResponse`]. Sets the
/// same status code the original handler returned, and picks the content-type to match: a 2xx
/// body is a serialized `TurnResponse` (`application/json`); a 4xx/5xx body is a serialized
/// `ProblemDetail` (`application/problem+json` per RFC 9457).
pub(crate) fn cached_response_into_axum(entry: crate::idempotency::CachedResponse) -> Response {
    let status = StatusCode::from_u16(entry.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let content_type = if status.is_success() {
        "application/json"
    } else {
        "application/problem+json"
    };
    (
        status,
        [(
            axum::http::header::CONTENT_TYPE,
            axum::http::HeaderValue::from_static(content_type),
        )],
        axum::body::Body::from(entry.body),
    )
        .into_response()
}

/// The `202 Accepted` a detached request is answered with: the turn as its record, and where to
/// read it from now on.
pub(crate) fn accepted_response(
    session_id: Uuid,
    record: &meka_base::turn::TurnRecord,
) -> Response {
    let location = format!("/v1/sessions/{session_id}/turns/{}", record.id);
    (
        StatusCode::ACCEPTED,
        [(axum::http::header::LOCATION, location)],
        Json(meka_runtime::view::TurnView::new(
            record,
            crate::errors::api_wording,
        )),
    )
        .into_response()
}

/// Record a detached request's admission against its `Idempotency-Key`, if it had one. The
/// admission is the whole of what the request was answered, so a replay answers the same 202
/// whatever became of the turn: the client chose not to wait, and the outcome is the turn
/// resource's to report.
pub(crate) async fn commit_accepted(
    ticket: Option<crate::idempotency::IdempotencyTicket>,
    record: &meka_base::turn::TurnRecord,
) {
    let Some(ticket) = ticket else {
        return;
    };
    match serde_json::to_vec(&meka_runtime::view::TurnView::new(
        record,
        crate::errors::api_wording,
    )) {
        Ok(bytes) => ticket.commit(StatusCode::ACCEPTED.as_u16(), bytes).await,
        // Dropped uncommitted, so the `Pending` entry goes and a retry re-executes rather than
        // meeting a permanent 409.
        Err(error) => tracing::warn!("failed to serialize the turn record for the key: {error}"),
    }
}

/// The 409 for a cancel of turn `turn_id` on session `session_id` while another, `running` when
/// it is known, is in flight.
pub(crate) fn turn_mismatch(
    session_id: Uuid,
    turn_id: Uuid,
    running: Option<Uuid>,
) -> ProblemDetail {
    let problem = ProblemDetail::new(
        ErrorKind::TurnMismatch,
        StatusCode::CONFLICT,
        format!("turn {turn_id} is not in flight on session {session_id}"),
    )
    .with("session_id", session_id.to_string());
    match running {
        Some(live) => problem.with("turn_id", live.to_string()),
        None => problem,
    }
}

/// The optional body of `POST /v1/sessions/{id}/cancel`.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct CancelRequest {
    /// Cancel only if this turn is the one in flight; another answers 409 `turn-mismatch`.
    #[serde(default)]
    pub(crate) turn_id: Option<Uuid>,
}

#[cfg(test)]
mod tests;
