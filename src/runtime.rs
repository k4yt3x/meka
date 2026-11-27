//! The layer that owns sessions, between the hosts and the agent. It begins with the child
//! session: what `agent_spawn` and `agent_followup` ask for through
//! [`meka_tools::subagent::ChildSessions`].

pub(crate) mod apply;
pub(crate) mod arrivals;
pub(crate) mod assembly;
#[allow(
    dead_code,
    reason = "what the hosts leave uncalled, the shell's move (step 4.9) calls or deletes"
)]
pub(crate) mod catalog;
pub(crate) mod children;
#[allow(
    dead_code,
    reason = "what the hosts leave uncalled, the shell's move (step 4.9) calls or deletes"
)]
pub(crate) mod doors;
pub(crate) mod edits;
#[allow(
    dead_code,
    reason = "what the hosts leave uncalled, the shell's move (step 4.9) calls or deletes"
)]
pub(crate) mod event;
#[allow(
    dead_code,
    reason = "what the hosts leave uncalled, the shell's move (step 4.9) calls or deletes"
)]
pub(crate) mod handle;
pub(crate) mod history;
#[allow(
    dead_code,
    reason = "what the hosts leave uncalled, the shell's move (step 4.9) calls or deletes"
)]
pub(crate) mod login;
pub(crate) mod observer;
#[allow(
    dead_code,
    reason = "what the hosts leave uncalled, the shell's move (step 4.9) calls or deletes"
)]
pub(crate) mod process;
pub(crate) mod prompt;
pub(crate) mod schedules;
#[allow(
    dead_code,
    reason = "what the hosts leave uncalled, the shell's move (step 4.9) calls or deletes"
)]
pub(crate) mod session;
#[allow(
    dead_code,
    reason = "what the hosts leave uncalled, the shell's move (step 4.9) calls or deletes"
)]
pub(crate) mod sink;
#[allow(
    dead_code,
    reason = "what the hosts leave uncalled, the shell's move (step 4.9) calls or deletes"
)]
pub(crate) mod stream;
#[allow(
    dead_code,
    reason = "what the hosts leave uncalled, the shell's move (step 4.9) calls or deletes"
)]
pub(crate) mod tree;
pub(crate) mod watcher;
