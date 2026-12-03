use super::*;

/// Compaction spend has to reach the totals without pretending to be a turn, so `/status`
/// agrees with the provider's bill while still reporting how many turns the user actually ran.
#[test]
fn untracked_tokens_add_spend_without_adding_a_turn() {
    let stats = SessionStats::default();
    stats.record_turn(&TokenUsage {
        input_tokens: 100,
        output_tokens: 10,
        ..Default::default()
    });
    stats.record_untracked_tokens(&TokenUsage {
        input_tokens: 900,
        output_tokens: 90,
        ..Default::default()
    });

    let snapshot = stats.snapshot();
    assert_eq!(snapshot.turns, 1, "the compaction must not count as a turn");
    assert_eq!(snapshot.input_tokens, 1_000);
    assert_eq!(snapshot.output_tokens, 100);
}

#[test]
fn recorded_turns_accumulate_token_usage() {
    let stats = SessionStats::default();
    stats.record_turn(&TokenUsage {
        input_tokens: 100,
        output_tokens: 50,
        cache_creation_input_tokens: 20,
        cache_read_input_tokens: 30,
    });
    stats.record_turn(&TokenUsage {
        input_tokens: 5,
        output_tokens: 7,
        cache_creation_input_tokens: 1,
        cache_read_input_tokens: 2,
    });
    let snap = stats.snapshot();
    assert_eq!(snap.turns, 2);
    assert_eq!(snap.input_tokens, 105);
    assert_eq!(snap.output_tokens, 57);
    assert_eq!(snap.cache_creation_input_tokens, 21);
    assert_eq!(snap.cache_read_input_tokens, 32);
    assert_eq!(snap.total_input_tokens(), 105 + 21 + 32);
}

#[test]
fn recorded_redactions_accumulate_images_and_bytes() {
    let stats = SessionStats::default();
    stats.record_redaction(&Redaction {
        images: 2,
        bytes: 4_000_000,
        positions: Vec::new(),
    });
    stats.record_redaction(&Redaction {
        images: 1,
        bytes: 2_000_000,
        positions: Vec::new(),
    });
    let snap = stats.snapshot();
    assert_eq!(snap.redactions, 2);
    assert_eq!(snap.redacted_images, 3);
    assert_eq!(snap.redacted_bytes, 6_000_000);
}

#[test]
fn a_turn_takes_the_next_position_and_only_a_person_advances_the_prompt_count() {
    let stats = SessionStats::default();
    assert_eq!(
        stats.stamp_turn(true),
        Some(TurnPosition {
            prompt_index: 1,
            turn_index: 1
        })
    );
    assert_eq!(
        stats.stamp_turn(false),
        Some(TurnPosition {
            prompt_index: 1,
            turn_index: 2
        })
    );
    assert_eq!(
        stats.stamp_turn(true),
        Some(TurnPosition {
            prompt_index: 2,
            turn_index: 3
        })
    );
    let snapshot = stats.snapshot();
    assert_eq!(
        snapshot.turn_position,
        Some(TurnPosition {
            prompt_index: 2,
            turn_index: 3
        })
    );
    // A resume continues from where the row left off.
    let resumed = SessionStats::from_snapshot(&snapshot);
    assert_eq!(
        resumed.stamp_turn(true),
        Some(TurnPosition {
            prompt_index: 3,
            turn_index: 4
        })
    );
}

#[test]
fn a_session_that_numbers_nothing_stays_that_way() {
    let stats = SessionStats::from_snapshot(&SessionStatsSnapshot {
        turns: 5,
        turn_position: None,
        ..Default::default()
    });
    assert_eq!(stats.stamp_turn(true), None);
    assert_eq!(stats.stamp_turn(true), None, "and it stays that way");
    assert_eq!(stats.snapshot().turn_position, None);
}

/// A tool is recorded once, where it was first called, whoever in the session called it.
#[test]
fn a_tool_is_recorded_once_where_it_was_first_called() {
    let tool = |name: &str, mcp: bool| ToolUsed {
        name: name.to_string(),
        mcp,
    };
    let stats = SessionStats::default();
    stats.record_tools_used([tool("agent_spawn", false), tool("file_read", false)]);
    stats.record_tools_used([
        tool("mcp__kv__fetch", true),
        tool("agent_spawn", false),
        tool("file_read", false),
    ]);
    assert_eq!(stats.tools_used(), vec![
        tool("agent_spawn", false),
        tool("file_read", false),
        tool("mcp__kv__fetch", true),
    ]);
}

/// Adopting a row replaces everything in place, the tools included, so the counters a session
/// is reopened with are its row's and nothing else's.
#[test]
fn adopting_a_row_replaces_every_field_in_place() {
    let stats = SessionStats::default();
    stats.stamp_turn(true);
    stats.record_turn(&TokenUsage {
        input_tokens: 7,
        output_tokens: 7,
        cache_creation_input_tokens: 7,
        cache_read_input_tokens: 7,
    });
    stats.record_tools_used([ToolUsed {
        name: "shell_run".to_string(),
        mcp: false,
    }]);
    let other = SessionStatsSnapshot {
        turns: 9,
        turn_position: None,
        input_tokens: 1,
        output_tokens: 2,
        cache_creation_input_tokens: 3,
        cache_read_input_tokens: 4,
        redactions: 5,
        redacted_images: 6,
        redacted_bytes: 7,
        tools_used: vec![ToolUsed {
            name: "web_fetch".to_string(),
            mcp: false,
        }],
    };
    stats.adopt(&other);
    let adopted = stats.snapshot();
    assert_eq!(adopted.turns, 9);
    assert_eq!(adopted.turn_position, None);
    assert_eq!(stats.stamp_turn(true), None, "the row numbers nothing");
    assert_eq!(
        (
            adopted.input_tokens,
            adopted.output_tokens,
            adopted.cache_creation_input_tokens,
            adopted.cache_read_input_tokens
        ),
        (1, 2, 3, 4)
    );
    assert_eq!(
        (
            adopted.redactions,
            adopted.redacted_images,
            adopted.redacted_bytes
        ),
        (5, 6, 7)
    );
    assert_eq!(adopted.tools_used, other.tools_used);
}

#[test]
fn from_snapshot_seeds_all_fields() {
    // Resume rebuilds the live counters from the persisted snapshot.
    let snapshot = SessionStatsSnapshot {
        turns: 3,
        turn_position: Some(TurnPosition {
            prompt_index: 2,
            turn_index: 3,
        }),
        input_tokens: 10,
        output_tokens: 20,
        cache_creation_input_tokens: 30,
        cache_read_input_tokens: 40,
        redactions: 1,
        redacted_images: 2,
        redacted_bytes: 1024,
        tools_used: vec![ToolUsed {
            name: "file_read".to_string(),
            mcp: false,
        }],
    };
    let round = SessionStats::from_snapshot(&snapshot).snapshot();
    assert_eq!(round.tools_used, snapshot.tools_used);
    assert_eq!(round.turns, 3);
    assert_eq!(round.turn_position, snapshot.turn_position);
    assert_eq!(round.input_tokens, 10);
    assert_eq!(round.output_tokens, 20);
    assert_eq!(round.cache_creation_input_tokens, 30);
    assert_eq!(round.cache_read_input_tokens, 40);
    assert_eq!(round.redactions, 1);
    assert_eq!(round.redacted_images, 2);
    assert_eq!(round.redacted_bytes, 1024);
    // A turn recorded after seeding accumulates on top of the seeded totals.
    let seeded = SessionStats::from_snapshot(&snapshot);
    seeded.record_turn(&TokenUsage {
        input_tokens: 5,
        output_tokens: 5,
        cache_creation_input_tokens: 0,
        cache_read_input_tokens: 0,
    });
    assert_eq!(seeded.snapshot().turns, 4);
    assert_eq!(seeded.snapshot().input_tokens, 15);
}

#[test]
fn cache_hit_pct_zero_when_no_input() {
    let snap = SessionStats::default().snapshot();
    assert_eq!(snap.cache_hit_pct(), 0);
}

#[test]
fn cache_hit_pct_rounds() {
    let stats = SessionStats::default();
    stats.record_turn(&TokenUsage {
        input_tokens: 10,
        output_tokens: 0,
        cache_creation_input_tokens: 5,
        cache_read_input_tokens: 85,
    });
    // total = 100, hit = 85
    assert_eq!(stats.snapshot().cache_hit_pct(), 85);
}

/// A session's counters, as an archive carries them, and the tools it called, as its row does,
/// are read only in the shape this build writes them.
#[test]
fn every_key_the_counters_write_is_required() {
    let snapshot = SessionStatsSnapshot {
        turns: 2,
        turn_position: Some(TurnPosition {
            prompt_index: 1,
            turn_index: 2,
        }),
        input_tokens: 1,
        output_tokens: 1,
        cache_creation_input_tokens: 1,
        cache_read_input_tokens: 1,
        redactions: 1,
        redacted_images: 1,
        redacted_bytes: 1,
        tools_used: vec![ToolUsed {
            name: "file_read".to_string(),
            mcp: false,
        }],
    };
    assert_eq!(
        crate::conversation::testing::keys_a_decode_fills_in(&snapshot),
        Vec::<String>::new()
    );
    let unnumbered = SessionStatsSnapshot {
        turn_position: None,
        ..snapshot
    };
    assert_eq!(
        crate::conversation::testing::keys_a_decode_fills_in(&unnumbered),
        Vec::<String>::new()
    );
}
