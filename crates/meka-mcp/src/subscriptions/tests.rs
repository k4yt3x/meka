use super::*;

/// The filter asks for every list-changed kind whatever the set holds, since the stream is
/// how a modern server's tool changes reach Meka at all, and names the URIs only when there
/// are some: an empty `resourceSubscriptions` is a request a server may answer with nothing.
#[test]
fn the_filter_asks_for_every_change_kind_and_the_uris_it_was_given() {
    let bare = listen_filter(&[]);
    assert_eq!(bare.tools_list_changed, Some(true));
    assert_eq!(bare.prompts_list_changed, Some(true));
    assert_eq!(bare.resources_list_changed, Some(true));
    assert_eq!(bare.resource_subscriptions, None);

    let watching = listen_filter(&["file:///a".to_string(), "file:///b".to_string()]);
    assert_eq!(watching.tools_list_changed, Some(true));
    assert_eq!(
        watching.resource_subscriptions,
        Some(vec!["file:///a".to_string(), "file:///b".to_string()])
    );
}

/// The reopen schedule doubles from one second to thirty across streams that end within
/// thirty seconds of opening, and starts over after one that lived longer.
#[test]
fn the_reopen_backoff_doubles_to_its_bound_and_starts_over_after_a_long_lived_stream() {
    assert_eq!(next_backoff(Duration::from_secs(1)), Duration::from_secs(2));
    assert_eq!(
        next_backoff(Duration::from_secs(16)),
        Duration::from_secs(30)
    );
    assert_eq!(
        next_backoff(Duration::from_secs(30)),
        Duration::from_secs(30)
    );
    assert_eq!(
        backoff_before_reopen(Duration::from_secs(8), Duration::from_secs(5)),
        Duration::from_secs(8)
    );
    assert_eq!(
        backoff_before_reopen(Duration::from_secs(8), Duration::from_secs(30)),
        Duration::from_secs(1)
    );
}

#[test]
fn the_set_is_ordered_and_deduplicated() {
    let subscriptions = Subscriptions::default();
    subscriptions.insert("file:///b");
    subscriptions.insert("file:///a");
    subscriptions.insert("file:///b");
    assert_eq!(subscriptions.uris(), vec!["file:///a", "file:///b"]);
    subscriptions.remove("file:///a");
    assert_eq!(subscriptions.uris(), vec!["file:///b"]);
}

/// The server's own end of a stream is its prerogative and reads as such; a stream cut
/// without a final result, or one Meka fell behind on, reads as what happened to it, never as
/// a debug rendering of the enum.
#[test]
fn an_end_is_told_in_words_and_the_server_s_own_is_no_warning() {
    let graceful = Ended::of(Some(&SubscriptionEnd::Graceful(
        rmcp::model::SubscriptionsListenResult::complete(rmcp::model::RequestId::Number(1)),
    )));
    assert!(graceful.by_the_server);
    let canceled = Ended::of(Some(&SubscriptionEnd::Cancelled));
    assert!(canceled.by_the_server);
    let abrupt = Ended::of(Some(&SubscriptionEnd::Abrupt));
    assert!(!abrupt.by_the_server);
    assert_eq!(
        abrupt.what,
        "notification stream ended without a final result"
    );
    let lagged = Ended::of(Some(&SubscriptionEnd::Lagged { capacity: 64 }));
    assert!(!lagged.by_the_server);
    assert!(lagged.what.contains("64 buffered"), "{}", lagged.what);
    for ended in [&graceful, &canceled, &abrupt, &lagged] {
        assert!(!ended.what.contains("Some("), "{}", ended.what);
    }
}
