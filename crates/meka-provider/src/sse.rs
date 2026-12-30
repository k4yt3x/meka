//! The SSE read loop every streaming driver shares.
//!
//! Each protocol decodes its own frames, and all agree on everything around them: a stall is
//! bounded by [`STREAM_IDLE_TIMEOUT`] and is a transport failure, cancellation is
//! [`MekaError::Interrupted`], a caller that hangs up ends the read without an error, and every
//! failure after the response head is announced on the channel before it is returned. That last one
//! is a contract with the agent's stream consumer, which logs the announcement and reports the
//! typed error the driver returns, so the classification (retryable or not) survives the channel. A
//! non-2xx status and an interrupt return without an announcement: nothing has been streamed, so
//! there is no thinking indicator to close and nothing for the consumer to log. A protocol with no
//! terminal frame says when its reply has ended ([`Protocol::reply_has_ended`]): a stall or a
//! failed connection from there on ends the stream and is no failure.

use futures::StreamExt;
use meka_base::error::{MAX_REPLY_BYTES, MekaError, Result};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::{STREAM_IDLE_TIMEOUT, StreamEvent};

/// What a protocol says after one frame.
pub(crate) enum Step {
    Continue,
    /// The message has ended; nothing after this frame is part of it.
    Finished,
    /// A send failed: nobody is listening any more.
    ReceiverGone,
}

/// How a read ended when nothing failed.
pub(crate) enum End {
    /// The protocol saw the message end.
    Finished,
    /// The byte stream stopped before the protocol saw the message end, or broke after a protocol
    /// with no terminal frame had read how the reply ended ([`Protocol::reply_has_ended`]).
    /// Whether that is a cut message is the protocol's to say: one that has already seen a stop
    /// reason is complete.
    Ended,
    /// The caller left. There is no half-written answer for anyone to act on, so this is not a
    /// failure; reported as one, an abandoned turn goes back through the retry path.
    ReceiverGone,
}

/// One event of a stream, as the event stream format dispatches it.
pub(crate) struct Event {
    /// The event's type: what its `event` field names, and `message` when it names none.
    pub(crate) event: String,
    /// The event's `data` lines, joined by line feeds.
    pub(crate) data: String,
}

impl Event {
    /// The event a decoded block dispatches. A block with no `data` field dispatches none: the
    /// format drops it, its type included.
    fn from_block(block: sse_stream::Sse) -> Option<Self> {
        Some(Self {
            data: block.data?,
            event: block
                .event
                .filter(|name| !name.is_empty())
                .unwrap_or_else(|| "message".to_owned()),
        })
    }
}

/// One protocol's frame decoding, kept between frames.
#[async_trait::async_trait]
pub(crate) trait Protocol: Send {
    /// Handle one decoded frame. An `Err` is announced on the channel by the loop before it is
    /// returned, so an implementation returns it bare.
    async fn frame(
        &mut self,
        event: Event,
        event_sender: &mpsc::Sender<StreamEvent>,
    ) -> Result<Step>;

    /// Whether the reply has said how it ended while its stream goes on, which only a protocol
    /// with no terminal frame answers yes to. A connection that fails or goes quiet from there on
    /// cuts only what the endpoint had left to state, too little to fail a reply that is already
    /// told, so the loop ends the stream as one that stopped.
    fn reply_has_ended(&self) -> bool {
        false
    }
}

/// Announce `message` on the channel, then hand back the error to return for it.
pub(crate) async fn stream_error(
    event_sender: &mpsc::Sender<StreamEvent>,
    message: String,
) -> MekaError {
    if event_sender
        .send(StreamEvent::Error(message.clone()))
        .await
        .is_err()
    {
        tracing::trace!("stream event receiver dropped");
    }
    MekaError::StreamError(message)
}

/// Send `events` to the stream's consumer in order; `false` once nobody is listening, with what
/// was left unsent.
pub(crate) async fn send_all(
    events: Vec<StreamEvent>,
    event_sender: &mpsc::Sender<StreamEvent>,
) -> bool {
    for event in events {
        if event_sender.send(event).await.is_err() {
            tracing::trace!("stream event receiver dropped");
            return false;
        }
    }
    true
}

/// A frame's `data` as JSON. A frame that is not is part of a reply Meka could not read, so the
/// attempt fails as any broken stream does rather than committing a reply with a hole in it.
pub(crate) fn frame_json(what: &str, data: &str) -> Result<serde_json::Value> {
    serde_json::from_str(data).map_err(|error| {
        MekaError::StreamError(format!("failed to parse a {what} SSE frame: {error}"))
    })
}

/// Read `response` as SSE to its end, handing each frame to `protocol`. `what` names the protocol
/// in messages.
pub(crate) async fn drive<P: Protocol>(
    response: reqwest::Response,
    what: &str,
    event_sender: &mpsc::Sender<StreamEvent>,
    cancellation: &CancellationToken,
    protocol: &mut P,
) -> Result<End> {
    drive_within(
        response,
        what,
        event_sender,
        cancellation,
        protocol,
        MAX_REPLY_BYTES,
    )
    .await
}

/// [`drive`] with one event bounded at `max_event_bytes`.
async fn drive_within<P: Protocol>(
    response: reqwest::Response,
    what: &str,
    event_sender: &mpsc::Sender<StreamEvent>,
    cancellation: &CancellationToken,
    protocol: &mut P,
    max_event_bytes: usize,
) -> Result<End> {
    let response = super::succeeded(
        response,
        what,
        meka_base::error::ProviderRequest::Completion,
        cancellation,
    )
    .await?;
    // Any byte restarts the idle clock, a comment line included: an endpoint keeping a silent
    // think alive sends `: PROCESSING` comments, which the decoder never hands up as an event.
    let last_byte = std::sync::Arc::new(std::sync::Mutex::new(tokio::time::Instant::now()));
    let body = response.bytes_stream().inspect({
        let last_byte = std::sync::Arc::clone(&last_byte);
        move |_| *meka_base::sync::lock(&last_byte) = tokio::time::Instant::now()
    });
    let mut event_stream = sse_stream::SseByteStream::new(bounded_events(body, max_event_bytes));
    loop {
        let quiet_until = *meka_base::sync::lock(&last_byte) + STREAM_IDLE_TIMEOUT;
        tokio::select! {
            _ = cancellation.cancelled() => {
                return Err(MekaError::Interrupted);
            }
            event = tokio::time::timeout_at(quiet_until, event_stream.next()) => {
                // Bounds silence, not the turn: a model still emitting deltas resets this on every
                // one. Without it a connection that dies without an RST leaves the turn parked on
                // a socket that will never speak again, for as long as the process runs.
                let Ok(event) = event else {
                    // Bytes that came in under an event still being assembled, or a comment,
                    // moved the clock: the wait goes on from them. `next` is cancel-safe, so the
                    // event in progress is not lost.
                    if *meka_base::sync::lock(&last_byte) + STREAM_IDLE_TIMEOUT > tokio::time::Instant::now() {
                        continue;
                    }
                    if protocol.reply_has_ended() {
                        tracing::debug!("the {what} stream went quiet after the reply ended");
                        return Ok(End::Ended);
                    }
                    let message = format!(
                        "idle timeout waiting for a {what} SSE event after {}s",
                        STREAM_IDLE_TIMEOUT.as_secs()
                    );
                    return Err(stream_error(event_sender, message).await);
                };
                let Some(event) = event else {
                    return Ok(End::Ended);
                };
                let event = match event {
                    Ok(event) => event,
                    Err(error) => match BodyError::behind(&error) {
                        // Permanent, not a stream error: the next attempt reads the same event.
                        Some(BodyError::EventTooLarge) => {
                            let message = format!(
                                "refused a {what} SSE event larger than {}",
                                meka_base::text::format_size(max_event_bytes)
                            );
                            if event_sender
                                .send(StreamEvent::Error(message.clone()))
                                .await
                                .is_err()
                            {
                                tracing::trace!("stream event receiver dropped");
                            }
                            return Err(MekaError::Provider(message));
                        }
                        Some(BodyError::Transport(error)) if protocol.reply_has_ended() => {
                            tracing::debug!(
                                "the {what} stream failed after the reply ended: {error}"
                            );
                            return Ok(End::Ended);
                        }
                        Some(BodyError::Transport(error)) => {
                            return Err(stream_error(event_sender, error.to_string()).await);
                        }
                        None => return Err(stream_error(event_sender, error.to_string()).await),
                    },
                };
                let Some(event) = Event::from_block(event) else {
                    continue;
                };
                match protocol.frame(event, event_sender).await {
                    Ok(Step::Continue) => {}
                    Ok(Step::Finished) => return Ok(End::Finished),
                    Ok(Step::ReceiverGone) => return Ok(End::ReceiverGone),
                    Err(error) => {
                        if event_sender
                            .send(StreamEvent::Error(error.to_string()))
                            .await
                            .is_err()
                        {
                            tracing::trace!("stream event receiver dropped");
                        }
                        return Err(error);
                    }
                }
            }
        }
    }
}

/// Why a byte of a streamed body is withheld from the SSE decoder.
#[derive(Debug, thiserror::Error)]
enum BodyError {
    /// The connection failed.
    #[error(transparent)]
    Transport(reqwest::Error),
    /// One event ran past the bound with no blank line to end it.
    #[error("event too large")]
    EventTooLarge,
}

impl BodyError {
    /// The body's failure behind a decoder's error, which the decoder hands back boxed; `None`
    /// when something else stopped the decoder, as bytes it refuses do.
    fn behind(error: &sse_stream::Error) -> Option<&Self> {
        match error {
            sse_stream::Error::Body(error) => error.downcast_ref(),
            _ => None,
        }
    }
}

/// The bytes of a streamed body, failing once an event runs past `max_bytes` without the blank
/// line that ends it. The decoder buffers an event whole until that line, so a reply with no line
/// end would otherwise be held until the connection closed, whatever its size.
fn bounded_events<S, B>(
    body: S,
    max_bytes: usize,
) -> impl futures::Stream<Item = std::result::Result<B, BodyError>>
where
    S: futures::Stream<Item = reqwest::Result<B>>,
    B: AsRef<[u8]>,
{
    body.scan(EventBound::new(max_bytes), |bound, chunk| {
        futures::future::ready(Some(match chunk {
            Ok(bytes) if bound.admit(bytes.as_ref()) => Ok(bytes),
            Ok(_) => Err(BodyError::EventTooLarge),
            Err(error) => Err(BodyError::Transport(error)),
        }))
    })
}

/// Bytes since the last blank line, and the line state that recognizes the next one.
///
/// An event ends at an empty line: two line ends in a row, with CRLF read as one, which is every
/// blank line the SSE grammar admits (CR, LF and CRLF all end a line).
struct EventBound {
    max_bytes: usize,
    since_boundary: usize,
    at_line_start: bool,
    after_carriage_return: bool,
}

impl EventBound {
    fn new(max_bytes: usize) -> Self {
        Self {
            max_bytes,
            since_boundary: 0,
            at_line_start: true,
            after_carriage_return: false,
        }
    }

    /// Count `bytes` toward the open event; `false` once it is past the bound.
    fn admit(&mut self, bytes: &[u8]) -> bool {
        for &byte in bytes {
            match byte {
                // The second half of a CRLF: the line ended at the CR, which was counted.
                b'\n' if self.after_carriage_return => {
                    self.after_carriage_return = false;
                    continue;
                }
                b'\r' | b'\n' => {
                    if self.at_line_start {
                        self.since_boundary = 0;
                    } else {
                        self.since_boundary += 1;
                    }
                    self.at_line_start = true;
                    self.after_carriage_return = byte == b'\r';
                }
                _ => {
                    self.since_boundary += 1;
                    self.at_line_start = false;
                    self.after_carriage_return = false;
                }
            }
            if self.since_boundary > self.max_bytes {
                return false;
            }
        }
        true
    }
}

#[cfg(test)]
mod tests;
