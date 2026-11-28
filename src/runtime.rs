//! The layer that owns sessions, between the hosts and the agent. It begins with the child
//! session: what `agent_spawn` and `agent_followup` ask for through
//! [`meka_tools::subagent::ChildSessions`].

pub(crate) mod apply;
pub(crate) mod arrivals;
pub(crate) mod assembly;
pub(crate) mod catalog;
pub(crate) mod children;
pub(crate) mod doors;
pub(crate) mod edits;
pub(crate) mod event;
pub(crate) mod handle;
pub(crate) mod history;
pub(crate) mod login;
pub(crate) mod observer;
pub(crate) mod process;
pub(crate) mod prompt;
pub(crate) mod schedules;
pub(crate) mod session;
pub(crate) mod sink;
pub(crate) mod stream;
pub(crate) mod tree;
pub(crate) mod watcher;
