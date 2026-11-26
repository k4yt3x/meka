//! The layer that owns sessions, between the hosts and the agent. It begins with the child
//! session: what `agent_spawn` and `agent_followup` ask for through
//! [`meka_tools::subagent::ChildSessions`].

#[allow(
    dead_code,
    reason = "no host calls the runtime; its tests are its only callers"
)]
pub(crate) mod apply;
#[allow(
    dead_code,
    reason = "no host calls the runtime; its tests are its only callers"
)]
pub(crate) mod arrivals;
pub(crate) mod assembly;
#[allow(
    dead_code,
    reason = "no host calls the runtime; its tests are its only callers"
)]
pub(crate) mod catalog;
pub(crate) mod children;
#[allow(
    dead_code,
    reason = "no host calls the runtime; its tests are its only callers"
)]
pub(crate) mod doors;
#[allow(
    dead_code,
    reason = "no host calls the runtime; its tests are its only callers"
)]
pub(crate) mod edits;
#[allow(
    dead_code,
    reason = "no host calls the runtime; its tests are its only callers"
)]
pub(crate) mod event;
#[allow(
    dead_code,
    reason = "no host calls the runtime; its tests are its only callers"
)]
pub(crate) mod handle;
#[allow(
    dead_code,
    reason = "no host calls the runtime; its tests are its only callers"
)]
pub(crate) mod history;
#[allow(
    dead_code,
    reason = "no host calls the runtime; its tests are its only callers"
)]
pub(crate) mod login;
#[allow(
    dead_code,
    reason = "no host calls the runtime; its tests are its only callers"
)]
pub(crate) mod observer;
#[allow(
    dead_code,
    reason = "no host calls the runtime; its tests are its only callers"
)]
pub(crate) mod process;
#[allow(
    dead_code,
    reason = "no host calls the runtime; its tests are its only callers"
)]
pub(crate) mod prompt;
#[allow(
    dead_code,
    reason = "no host calls the runtime; its tests are its only callers"
)]
pub(crate) mod schedules;
#[allow(
    dead_code,
    reason = "no host calls the runtime; its tests are its only callers"
)]
pub(crate) mod session;
#[allow(
    dead_code,
    reason = "no host calls the runtime; its tests are its only callers"
)]
pub(crate) mod sink;
#[allow(
    dead_code,
    reason = "no host calls the runtime; its tests are its only callers"
)]
pub(crate) mod stream;
#[allow(
    dead_code,
    reason = "no host calls the runtime; its tests are its only callers"
)]
pub(crate) mod tree;
#[allow(
    dead_code,
    reason = "no host calls the runtime; its tests are its only callers"
)]
pub(crate) mod watcher;
