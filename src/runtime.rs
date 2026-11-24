//! The layer that owns sessions, between the hosts and the agent. It begins with the child
//! session: what `agent_spawn` and `agent_followup` ask for through
//! [`crate::tools::subagent::ChildSessions`].

pub(crate) mod children;
