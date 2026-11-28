//! The layer that owns sessions, between the hosts and the agent. It begins with the child
//! session: what `agent_spawn` and `agent_followup` ask for through
//! [`meka_tools::subagent::ChildSessions`].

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

pub mod apply;
pub(crate) mod arrivals;
pub mod assembly;
pub mod catalog;
pub(crate) mod children;
pub mod doors;
pub mod edits;
pub mod event;
pub mod handle;
pub mod history;
pub mod installation;
pub mod login;
pub mod observer;
pub mod process;
pub mod prompt;
pub(crate) mod scheduler;
pub mod schedules;
pub(crate) mod session;
pub(crate) mod sink;
pub mod stream;
pub mod tree;
pub mod view;
pub(crate) mod watcher;
