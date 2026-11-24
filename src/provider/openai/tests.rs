use super::parse_usage;

/// A Responses `usage` counts its cached tokens inside `input_tokens`; the agent counts them
/// once, as reads, so `/status` reports a hit rate instead of a flat zero.
#[test]
fn cached_tokens_come_out_of_the_responses_input_total() {
    let usage = parse_usage(
        &serde_json::json!({
            "input_tokens": 23465,
            "input_tokens_details": {"cache_write_tokens": 0, "cached_tokens": 20864},
            "output_tokens": 287,
            "output_tokens_details": {"reasoning_tokens": 192},
        }),
        "input_tokens",
        "input_tokens_details",
        "output_tokens",
    );
    assert_eq!(usage.input_tokens, 23465 - 20864);
    assert_eq!(usage.cache_read_input_tokens, 20864);
    assert_eq!(usage.cache_creation_input_tokens, 0);
    assert_eq!(usage.output_tokens, 287);
}

/// Chat Completions names the same three things differently and is read the same way.
#[test]
fn cached_tokens_come_out_of_the_chat_completions_prompt_total() {
    let usage = parse_usage(
        &serde_json::json!({
            "prompt_tokens": 1200,
            "prompt_tokens_details": {"cached_tokens": 1024},
            "completion_tokens": 40,
        }),
        "prompt_tokens",
        "prompt_tokens_details",
        "completion_tokens",
    );
    assert_eq!(usage.input_tokens, 176);
    assert_eq!(usage.cache_read_input_tokens, 1024);
    assert_eq!(usage.output_tokens, 40);
}

/// The tokens an endpoint wrote to its cache are part of the input total too, and count once,
/// as writes, on either wire.
#[test]
fn cache_writes_come_out_of_the_input_total() {
    let usage = parse_usage(
        &serde_json::json!({
            "prompt_tokens": 1000,
            "prompt_tokens_details": {"cached_tokens": 100, "cache_write_tokens": 800},
            "completion_tokens": 5,
        }),
        "prompt_tokens",
        "prompt_tokens_details",
        "completion_tokens",
    );
    assert_eq!(usage.input_tokens, 100);
    assert_eq!(usage.cache_read_input_tokens, 100);
    assert_eq!(usage.cache_creation_input_tokens, 800);
}

/// An endpoint that reports no details, or a cached count past the total, leaves the input
/// whole rather than negative.
#[test]
fn a_usage_without_details_is_all_live_input() {
    let plain = parse_usage(
        &serde_json::json!({"input_tokens": 42, "output_tokens": 7}),
        "input_tokens",
        "input_tokens_details",
        "output_tokens",
    );
    assert_eq!(plain.input_tokens, 42);
    assert_eq!(plain.cache_read_input_tokens, 0);

    let overstated = parse_usage(
        &serde_json::json!({"input_tokens": 10, "input_tokens_details": {"cached_tokens": 50}}),
        "input_tokens",
        "input_tokens_details",
        "output_tokens",
    );
    assert_eq!(overstated.input_tokens, 0);
    assert_eq!(overstated.cache_read_input_tokens, 10);
}
