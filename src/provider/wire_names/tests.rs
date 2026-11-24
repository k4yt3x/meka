use super::*;
use crate::provider::mock::{MockEvent, MockProvider, MockStopReason};

fn tool(name: &str) -> ToolDefinition {
    ToolDefinition {
        name: name.to_string(),
        description: "a tool".to_string(),
        parameters: serde_json::json!({"type": "object"}),
        ..Default::default()
    }
}

/// A name that fits goes as it is; one past the cap is cut to exactly the cap, the same way
/// every time, and two names that share their head still differ.
#[test]
fn a_name_past_the_cap_is_cut_to_it_and_stays_distinct() {
    assert_eq!(wire_name("mcp__exa__search", 64), "mcp__exa__search");
    let long = format!("mcp__server__{}", "a".repeat(80));
    let other = format!("mcp__server__{}b", "a".repeat(80));
    let cut = wire_name(&long, 64);
    assert_eq!(cut.len(), 64);
    assert_eq!(cut, wire_name(&long, 64));
    assert_ne!(cut, wire_name(&other, 64));
}

/// A consumer that stops reading ends the stream underneath as it would have ended the
/// driver's own: the driver's sends fail and it returns, rather than waiting on a full channel
/// nobody drains.
#[tokio::test]
async fn a_consumer_that_stops_reading_ends_the_driver() {
    let long = format!("mcp__server__{}", "x".repeat(80));
    let mut events: Vec<MockEvent> = (0..16)
        .map(|index| MockEvent::Text {
            text: format!("part {index}"),
        })
        .collect();
    events.push(MockEvent::MessageEnd {
        stop_reason: MockStopReason::EndTurn,
    });
    let provider = cap_tool_names(Arc::new(MockProvider::from_rounds(vec![events])), 64);
    let tools = [tool(&long)];
    let history = [Message::user("go")];
    let (sender, receiver) = mpsc::channel(1);
    drop(receiver);
    let streamed = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        provider.stream(
            CompletionRequest::new("", &history, &tools),
            sender,
            CancellationToken::new(),
        ),
    )
    .await;
    assert!(streamed.is_ok(), "the driver returned");
}

/// A search that names a tool by its cut name, the name the model was shown, finds the tool by
/// its whole name.
#[tokio::test]
async fn a_search_names_a_cut_tool_by_its_whole_name() {
    let long = format!("mcp__server__{}", "x".repeat(140));
    let short = wire_name(&long, 128).into_owned();
    let mock = Arc::new(MockProvider::from_rounds(vec![vec![
        MockEvent::ToolUseStart {
            id: "call-1".to_string(),
            name: SEARCH_TOOL_NAME.to_string(),
        },
        MockEvent::ToolUseEnd {
            input: serde_json::json!({"names": [short]}),
        },
        MockEvent::MessageEnd {
            stop_reason: MockStopReason::ToolUse,
        },
    ]]));
    let provider = cap_tool_names(mock, 128);
    let tools = [tool(&long)];
    let history = [Message::user("go")];
    let (sender, mut receiver) = mpsc::channel(16);
    provider
        .stream(
            CompletionRequest::new("", &history, &tools),
            sender,
            CancellationToken::new(),
        )
        .await
        .expect("streams");
    let mut searched = None;
    while let Some(event) = receiver.recv().await {
        if let StreamEvent::ToolUseEnd { input, .. } = event {
            searched = Some(input);
        }
    }
    assert_eq!(searched, Some(serde_json::json!({"names": [long]})));
}

/// A search the history holds goes out naming the tools as the model was shown them, cut,
/// as the call it restores on the way in was sent, whether or not the catalog still holds
/// the tool.
#[tokio::test]
async fn a_search_in_the_history_goes_out_under_the_cut_names() {
    let long = format!("mcp__server__{}", "x".repeat(80));
    let short = wire_name(&long, 64).into_owned();
    let mock = Arc::new(MockProvider::from_rounds(vec![vec![
        MockEvent::MessageEnd {
            stop_reason: MockStopReason::EndTurn,
        },
    ]]));
    let provider = cap_tool_names(mock.clone(), 64);
    let history = [Message::user("go"), Message {
        role: meka_base::conversation::Role::Assistant,
        content: vec![ContentBlock::ToolUse {
            id: "call-1".to_string(),
            name: SEARCH_TOOL_NAME.to_string(),
            input: serde_json::json!({"names": [long, "short_one"]}),
            unparsed: None,
            provider_fields: None,
        }],
        provider_fields: None,
    }];
    let (sender, mut receiver) = mpsc::channel(16);
    provider
        .stream(
            CompletionRequest::new("", &history, &[]),
            sender,
            CancellationToken::new(),
        )
        .await
        .expect("streams");
    while receiver.recv().await.is_some() {}
    let sent = mock.streams();
    let ContentBlock::ToolUse { input, .. } = &sent[0].messages[1].content[0] else {
        panic!("{:?}", sent[0].messages[1]);
    };
    assert_eq!(input, &serde_json::json!({"names": [short, "short_one"]}));
}

/// The wire sees only cut names, in the catalog and in the history, and the call the model
/// makes under one comes back under the whole name the rest of Meka knows.
#[tokio::test]
async fn a_request_carries_cut_names_and_the_reply_comes_back_whole() {
    let long = format!("mcp__server__{}", "x".repeat(80));
    let short = wire_name(&long, 64).into_owned();
    let mock = Arc::new(MockProvider::from_rounds(vec![vec![
        MockEvent::ToolUseStart {
            id: "call-2".to_string(),
            name: short.clone(),
        },
        MockEvent::ToolUseEnd {
            input: serde_json::json!({}),
        },
        MockEvent::MessageEnd {
            stop_reason: MockStopReason::ToolUse,
        },
    ]]));
    let provider = cap_tool_names(mock.clone(), 64);
    let tools = [tool(&long)];
    let history = [Message::user("go"), Message {
        role: meka_base::conversation::Role::Assistant,
        content: vec![ContentBlock::ToolUse {
            id: "call-1".to_string(),
            name: long.clone(),
            input: serde_json::json!({}),
            unparsed: None,
            provider_fields: None,
        }],
        provider_fields: None,
    }];
    let (sender, mut receiver) = mpsc::channel(16);
    provider
        .stream(
            CompletionRequest::new("", &history, &tools),
            sender,
            CancellationToken::new(),
        )
        .await
        .expect("streams");
    let mut started = Vec::new();
    while let Some(event) = receiver.recv().await {
        if let StreamEvent::ToolUseStart { name, .. } = event {
            started.push(name);
        }
    }
    assert_eq!(started, std::slice::from_ref(&long));
    let sent = mock.streams();
    assert_eq!(sent[0].tools[0].name, short);
    assert!(
        matches!(&sent[0].messages[1].content[0], ContentBlock::ToolUse { name, .. } if *name == short),
        "the history's call goes under the cut name too"
    );
}
