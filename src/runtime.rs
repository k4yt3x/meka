//! The layer that owns sessions, between the hosts and the agent. It begins with the child
//! session: what `agent_spawn` and `agent_followup` ask for through
//! [`meka_tools::subagent::ChildSessions`].

pub(crate) mod apply;
pub(crate) mod arrivals;
pub(crate) mod assembly;
#[allow(
    dead_code,
    reason = "called by the one-shot, the screen and `meka acp`, and by `meka serve` under its \
              switch in a build with the mock provider; what they leave uncalled, steps 4.2f \
              to 4.9 call"
)]
pub(crate) mod catalog;
pub(crate) mod children;
#[allow(
    dead_code,
    reason = "called by the one-shot, the screen and `meka acp`, and by `meka serve` under its \
              switch in a build with the mock provider; what they leave uncalled, steps 4.2f \
              to 4.9 call"
)]
pub(crate) mod doors;
pub(crate) mod edits;
#[allow(
    dead_code,
    reason = "called by the one-shot, the screen and `meka acp`, and by `meka serve` under its \
              switch in a build with the mock provider; what they leave uncalled, steps 4.2f \
              to 4.9 call"
)]
pub(crate) mod event;
#[allow(
    dead_code,
    reason = "called by the one-shot, the screen and `meka acp`, and by `meka serve` under its \
              switch in a build with the mock provider; what they leave uncalled, steps 4.2f \
              to 4.9 call"
)]
pub(crate) mod handle;
pub(crate) mod history;
#[allow(
    dead_code,
    reason = "called by the one-shot, the screen and `meka acp`, and by `meka serve` under its \
              switch in a build with the mock provider; what they leave uncalled, steps 4.2f \
              to 4.9 call"
)]
pub(crate) mod login;
pub(crate) mod observer;
#[allow(
    dead_code,
    reason = "called by the one-shot, the screen and `meka acp`, and by `meka serve` under its \
              switch in a build with the mock provider; what they leave uncalled, steps 4.2f \
              to 4.9 call"
)]
pub(crate) mod process;
pub(crate) mod prompt;
pub(crate) mod schedules;
#[allow(
    dead_code,
    reason = "called by the one-shot, the screen and `meka acp`, and by `meka serve` under its \
              switch in a build with the mock provider; what they leave uncalled, steps 4.2f \
              to 4.9 call"
)]
pub(crate) mod session;
#[allow(
    dead_code,
    reason = "called by the one-shot, the screen and `meka acp`, and by `meka serve` under its \
              switch in a build with the mock provider; what they leave uncalled, steps 4.2f \
              to 4.9 call"
)]
pub(crate) mod sink;
#[allow(
    dead_code,
    reason = "called by the one-shot, the screen and `meka acp`, and by `meka serve` under its \
              switch in a build with the mock provider; what they leave uncalled, steps 4.2f \
              to 4.9 call"
)]
pub(crate) mod stream;
#[allow(
    dead_code,
    reason = "called by the one-shot, the screen and `meka acp`, and by `meka serve` under its \
              switch in a build with the mock provider; what they leave uncalled, steps 4.2f \
              to 4.9 call"
)]
pub(crate) mod tree;
pub(crate) mod watcher;
