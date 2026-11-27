//! `POST /v1/sessions/{id}/turns` and `POST /v1/sessions/{id}/cancel` on the runtime. A turn is
//! parsed, keyed and checked as today, then started on the session's handle in one of three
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
    conversation::ContentBlock, error::MekaError, frontend::APPROVAL_TIMEOUT, image::ImageSource,
    turn::CancelReason,
};
use tokio::sync::oneshot;
use uuid::Uuid;

use super::{
    feed::{Reading, Source, capabilities, frames_of},
    frames::{HeldAnswer, Reader, ReaderTerms},
    state::ServeState,
};
use crate::{
    host::http::{
        errors::{ErrorKind, ProblemDetail},
        handlers::{
            sessions::turn_in_flight_conflict,
            turn::{
                CancelRequest, ImageInput, KeyLookup, PendingImage, TurnRequest, TurnResponse,
                accepted_response, commit_accepted, commit_idempotency, decode_turn_images,
                idempotency_header, invalid_image, look_up_key, refuse_images_without_vision,
                sse_response, stored_source, turn_mismatch,
            },
        },
        idempotency::{IdempotencyTicket, hash_body},
        reattach::agent_build_problem,
        scope,
    },
    runtime::{
        catalog::Listed,
        event::{Event, ReadFrom, TurnEvent},
        handle::{NewTurn, Pending, SessionHandle, TurnAdmitted, TurnInput, TurnOrigin},
        observer::{ElicitationKinds, Observer, Subscription},
    },
};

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
    crate::host::http::handlers::turn::hold_before_admission(state.turn_hold.as_deref()).await;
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
        let turn = start(state, session_id, &handle, new).await?;
        let record = state
            .runtime
            .catalog()
            .turn(session_id, turn)
            .await
            .map_err(|error| {
                ProblemDetail::internal_sanitized("failed to read the admitted turn", error)
                    .with("session_id", session_id.to_string())
            })?
            .turn;
        commit_accepted(ticket, &record).await;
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
        let turn = start(state, session_id, &handle, new).await?;
        if !held {
            match state.runtime.catalog().turn(session_id, turn).await {
                Ok(admitted) => commit_accepted(ticket, &admitted.turn).await,
                Err(error) => tracing::warn!(
                    "failed to read turn {turn}'s record, so its key is not committed: {error}"
                ),
            }
        }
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
            // The session's task died under the turn, as today's turn task panicking answers.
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

/// What a turn on session `session_id` is refused with, for `error`: busy and the cap in the words
/// they have today, the rest as every session's refusal.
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
/// skills door finds it: refused as today, an unknown or unreadable skill a 422 naming why, and a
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
    match state
        .runtime
        .catalog()
        .stop(session_id, turn_id, CancelReason::Client)
        .await
    {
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
