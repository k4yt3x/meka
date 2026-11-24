//! Meka's base layer: the model of a conversation and its records, the configuration, the sandbox,
//! the workspace and the OS utilities that every layer above is built on. It names nothing above
//! itself.

// A test panics on failure by design, so the workspace's `[workspace.lints.clippy]` panic lints
// are relaxed for test builds alone.
#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::unreachable,
        clippy::indexing_slicing,
        clippy::match_wildcard_for_single_variants,
        clippy::significant_drop_tightening,
        clippy::redundant_clone,
        clippy::unused_async
    )
)]

pub mod checklist;
pub mod clock;
pub mod config;
pub mod conversation;
pub mod entry;
pub mod error;
pub mod frontend;
pub mod fs;
pub mod image;
pub mod inbox;
pub mod instructions;
pub mod memory;
pub mod oauth;
pub mod paths;
pub mod permission;
pub mod process;
pub mod sandbox;
pub mod schedule;
pub mod skills;
pub mod stats;
pub mod streams;
pub mod sync;
pub mod task;
pub mod text;
pub mod tokens;
pub mod turn;
pub mod workspace;
