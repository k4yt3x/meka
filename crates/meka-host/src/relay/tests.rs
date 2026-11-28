use super::*;

/// A full queue does not block the layer. The queue is drained only by the screen's frame
/// loop, so an offer that waited for room could wait on the very task doing the logging.
#[test]
fn a_full_queue_does_not_block_a_log_line() {
    let relay = Relay::new();
    let (sender, receiver) = std::sync::mpsc::sync_channel(1);
    relay.install(sender);
    relay.set_screen_attached(true);
    let (done, finished) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for message in ["first", "second", "third"] {
            relay.offer(LogLine {
                at: chrono::Utc::now(),
                level: tracing::Level::WARN,
                target: "meka".to_string(),
                message: message.to_string(),
                shown: true,
            });
        }
        done.send(()).expect("report");
    });
    finished
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("the third line blocked on a queue nobody drains");
    // Held to here: once the receiver is gone the channel answers `Disconnected`, which never
    // blocks either, and the test would pass without a full queue.
    drop(receiver);
}

/// A queue handed back to stderr writes the lines the user's filter shows, not the ones the
/// screen queued at a finer level for `/log`.
#[test]
fn a_released_queue_writes_only_what_the_filter_shows() {
    let (sender, receiver) = std::sync::mpsc::sync_channel(4);
    let logs = ScreenLogs { receiver };
    for (message, shown) in [("kept", true), ("hidden", false)] {
        sender
            .send(LogLine {
                at: chrono::Utc::now(),
                level: tracing::Level::INFO,
                target: "meka".to_string(),
                message: message.to_string(),
                shown,
            })
            .expect("queue");
    }
    let lines = logs.drain_shown();
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].ends_with("meka: kept"), "{lines:?}");
}

/// An event's fields read as the formatting layer prints them: the message, then the rest.
#[test]
fn an_event_s_fields_become_its_message() {
    use tracing::field::Visit;
    let mut fields = Fields::default();
    fields.record_str(&field("message"), "stream error");
    fields.record_debug(&field("attempt"), &2);
    assert_eq!(fields.into_message(), "stream error attempt=2");
}

/// A record the `log` crate bridged is the row the formatting layer's line would be: named by
/// the record's own target, read against the user's filter under that target, and without
/// the `log.*` fields that carry it.
#[test]
fn a_bridged_log_record_reads_as_its_line_would() {
    use tracing_subscriber::layer::SubscriberExt as _;
    let relay = Relay::new();
    let (sender, receiver) = std::sync::mpsc::sync_channel(4);
    relay.install(sender);
    relay.set_screen_attached(true);
    let layer = ScreenLayer {
        shown: tracing_subscriber::EnvFilter::new("warn,arboard=error"),
        relay: relay.clone(),
    };
    let _scoped = tracing::subscriber::set_default(tracing_subscriber::registry().with(layer));
    tracing_log::format_trace(
        &tracing_log::log::Record::builder()
            .level(tracing_log::log::Level::Warn)
            .target("arboard::platform::linux::x11")
            .module_path(Some("arboard::platform::linux::x11"))
            .file(Some("x11.rs"))
            .line(Some(791))
            .args(format_args!("Could not hand the clipboard contents over."))
            .build(),
    )
    .expect("the record reaches the thread's subscriber");
    let line = receiver.try_recv().expect("the record is a line");
    assert_eq!(line.level, tracing::Level::WARN);
    assert_eq!(line.target, "arboard::platform::linux::x11");
    assert_eq!(line.message, "Could not hand the clipboard contents over.");
    assert!(
        !line.shown,
        "`arboard=error` is read against the record's target, not against `log`"
    );
}

fn field(name: &'static str) -> tracing::field::Field {
    use tracing::{callsite::Callsite, metadata::Kind};
    struct Site;
    static META: tracing::Metadata<'static> = tracing::Metadata::new(
        "test",
        "test",
        tracing::Level::INFO,
        None,
        None,
        None,
        tracing::field::FieldSet::new(
            &["message", "attempt"],
            tracing::callsite::Identifier(&SITE),
        ),
        Kind::EVENT,
    );
    static SITE: Site = Site;
    impl Callsite for Site {
        fn set_interest(&self, _: tracing::subscriber::Interest) {}

        fn metadata(&self) -> &tracing::Metadata<'_> {
            &META
        }
    }
    META.fields()
        .field(name)
        .expect("a field of the test's set")
}

/// With no screen attached (every non-interactive command) the whole line reaches stderr, none
/// of it swallowed by a screen that is not there.
#[test]
fn a_host_without_a_screen_writes_to_stderr() {
    let relay = Relay::new();
    relay.set_screen_attached(false);
    let line = b"WARN config.toml could not be read\n";
    let written = relay
        .make_writer()
        .write(line)
        .expect("plain stderr is the fallback for `meka mcp list` and friends");
    assert_eq!(
        written,
        line.len(),
        "nothing is dropped on the way to stderr"
    );
}
