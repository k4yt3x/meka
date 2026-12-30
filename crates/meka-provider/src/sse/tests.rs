use super::*;

/// The count restarts at every blank line the grammar admits, and nowhere else: a CRLF is one
/// line end, so a lone LF after a CR opens nothing.
#[test]
fn an_event_is_counted_between_blank_lines() {
    let mut bound = EventBound::new(12);
    assert!(bound.admit(b"data: 1234\n\n"));
    assert!(bound.admit(b"data: 5678\r\n\r\n"));
    assert!(bound.admit(b"data: 9\r\r"));
    assert!(bound.admit(b"data: 1234"));
    assert!(!bound.admit(b"567"), "a line past the bound with no end");

    let mut split = EventBound::new(4);
    assert!(split.admit(b"ab\r\n"));
    assert!(
        split.admit(b"\r\n"),
        "the blank line arrives in its own chunk"
    );
    assert!(split.admit(b"abcd"));
    assert!(!split.admit(b"e"));
}

struct Discard;

#[async_trait::async_trait]
impl Protocol for Discard {
    async fn frame(
        &mut self,
        _event: Event,
        _event_sender: &mpsc::Sender<StreamEvent>,
    ) -> Result<Step> {
        Ok(Step::Continue)
    }
}

/// A stream whose endpoint says only that it is still there, in comment lines, for longer than
/// the idle bound is not cut: any byte restarts the clock, and the event that follows lands.
///
/// The body comes from memory rather than a socket: the paused clock skips ahead whenever the
/// runtime finds nothing ready, and a keepalive still in flight on a loopback that delivers
/// late (macOS) would be skipped past to the idle deadline.
#[tokio::test(start_paused = true)]
async fn keepalive_comments_hold_a_quiet_stream_open() {
    let body = async_stream::stream! {
        for _ in 0..3 {
            tokio::time::sleep(STREAM_IDLE_TIMEOUT * 2 / 3).await;
            yield Ok::<_, std::io::Error>(": waiting\n");
        }
        yield Ok("data: {}\n\n");
    };
    let response: reqwest::Response = http::Response::builder()
        .status(200)
        .header("content-type", "text/event-stream")
        .body(reqwest::Body::wrap_stream(body))
        .expect("build response")
        .into();
    let (event_sender, _events) = mpsc::channel(8);
    let outcome = drive_within(
        response,
        "test",
        &event_sender,
        &CancellationToken::new(),
        &mut Discard,
        1024,
    )
    .await;
    if let Err(error) = outcome {
        panic!("the quiet stream was cut: {error}");
    }
}

/// An event past the bound ends the stream with a permanent error, announced on the channel
/// like every other failure after the head, rather than a stream error the turn would retry.
#[tokio::test]
async fn an_oversized_event_ends_the_stream_for_good() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let address = listener.local_addr().expect("address");
    let peer = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        let mut head = Vec::new();
        let mut chunk = [0u8; 1024];
        while !head.ends_with(b"\r\n\r\n") {
            let read = socket.read(&mut chunk).await.expect("the request arrives");
            assert!(read > 0, "the client closed the connection");
            head.extend_from_slice(&chunk[..read]);
        }
        let mut raw = b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\
                            transfer-encoding: chunked\r\n\r\n806\r\ndata: "
            .to_vec();
        raw.extend(std::iter::repeat_n(b'x', 2048));
        raw.extend_from_slice(b"\r\n0\r\n\r\n");
        socket.write_all(&raw).await.expect("answer");
    });

    let response = reqwest::Client::new()
        .get(format!("http://{address}/"))
        .send()
        .await
        .expect("the head arrives");
    let (event_sender, mut events) = mpsc::channel(8);
    let Err(error) = drive_within(
        response,
        "test",
        &event_sender,
        &CancellationToken::new(),
        &mut Discard,
        1024,
    )
    .await
    else {
        panic!("an oversized event is refused");
    };
    peer.await.expect("the peer finished");

    assert!(matches!(error, MekaError::Provider(_)), "{error}");
    assert!(error.to_string().contains("1.0 KiB"), "{error}");
    assert!(
        matches!(events.try_recv(), Ok(StreamEvent::Error(_))),
        "the failure is announced on the channel first"
    );
}

/// Every event a stream hands up, as the protocol receives it.
#[derive(Default)]
struct Collect(Vec<(String, String)>);

#[async_trait::async_trait]
impl Protocol for Collect {
    async fn frame(
        &mut self,
        event: Event,
        _event_sender: &mpsc::Sender<StreamEvent>,
    ) -> Result<Step> {
        self.0.push((event.event, event.data));
        Ok(Step::Continue)
    }
}

/// The events `drive` hands up, type then data, for a body that arrives in `chunks`.
async fn events_of(chunks: &[&'static [u8]]) -> Result<Vec<(String, String)>> {
    let chunks: Vec<std::result::Result<&'static [u8], std::io::Error>> =
        chunks.iter().copied().map(Ok).collect();
    let response: reqwest::Response = http::Response::builder()
        .status(200)
        .header("content-type", "text/event-stream")
        .body(reqwest::Body::wrap_stream(futures::stream::iter(chunks)))
        .expect("build response")
        .into();
    let (event_sender, _events) = mpsc::channel(8);
    let mut protocol = Collect::default();
    drive_within(
        response,
        "test",
        &event_sender,
        &CancellationToken::new(),
        &mut protocol,
        1024,
    )
    .await?;
    Ok(protocol.0)
}

fn event(name: &str, data: &str) -> (String, String) {
    (name.to_owned(), data.to_owned())
}

/// A stream may open with a byte order mark, which is no part of its first line, however the
/// mark's three bytes arrive.
#[tokio::test]
async fn a_byte_order_mark_at_the_head_of_a_stream_is_skipped() {
    let arrivals: [&[&'static [u8]]; 3] = [
        &[b"\xEF\xBB\xBFdata: {}\n\n"],
        &[b"\xEF\xBB\xBF", b"data: {}\n\n"],
        &[b"\xEF", b"\xBB\xBFda", b"ta: {}\n\n"],
    ];
    for chunks in arrivals {
        let events = events_of(chunks).await.expect("the stream is read");
        assert_eq!(events, [event("message", "{}")], "{chunks:?}");
    }
}

/// What a block dispatches is the format's to say: an event with no type, or an empty one, is a
/// `message`, its data lines are joined, an empty `data` field is data, and a block with no data
/// at all dispatches nothing, so its type does not leak into the event after it, and a block the
/// stream ends inside dispatches nothing either.
#[tokio::test]
async fn a_block_dispatches_as_the_event_stream_format_defines() {
    let events = events_of(&[b"data: plain\n\n\
          event:\ndata: untyped\n\n\
          event: named\ndata: one\ndata: two\n\n\
          event: empty\ndata:\n\n\
          event: orphan\nid: 7\n\n\
          data: after\n\n\
          event: cut\ndata: never ended"])
    .await
    .expect("the stream is read");
    assert_eq!(events, [
        event("message", "plain"),
        event("message", "untyped"),
        event("named", "one\ntwo"),
        event("empty", ""),
        event("message", "after"),
    ]);
}

/// A line the format gives no meaning (a field it does not define, a comment) is skipped, a
/// field with no colon has an empty value, and a repeated `event` field is the last one. None
/// of them fails a stream: an endpoint's extension would otherwise cost a whole reply.
#[tokio::test]
async fn a_line_the_format_does_not_define_is_skipped() {
    let events = events_of(&[
        b": keepalive\nextension: 1\nretry: soon\nevent: first\nevent: last\ndata\ndata: x\r\n\r\n",
    ])
    .await
    .expect("the stream is read");
    assert_eq!(events, [event("last", "\nx")]);
}

/// Bytes the decoder refuses, a `data` field that is not UTF-8, fail the attempt as a broken
/// stream does: a reply with a hole in it is not committed.
#[tokio::test]
async fn data_that_is_not_utf_8_fails_the_attempt() {
    let Err(error) = events_of(&[b"data: {}\n\ndata: \xFF\n\n"]).await else {
        panic!("the stream is refused");
    };
    assert!(matches!(error, MekaError::StreamError(_)), "{error}");
}
