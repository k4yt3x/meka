//! The layer that owns sessions, between the hosts and the agent. It begins with the child
//! session: what `agent_spawn` and `agent_followup` ask for through
//! [`meka_tools::subagent::ChildSessions`].

#[allow(
    dead_code,
    reason = "called by the one-shot and the screen, and by `meka serve` and `meka acp` under \
              their switches in a build with the mock provider; what they leave uncalled, \
              steps 4.2f to 4.9 call"
)]
pub(crate) mod apply;
pub(crate) mod arrivals;
pub(crate) mod assembly;
#[allow(
    dead_code,
    reason = "called by the one-shot and the screen, and by `meka serve` and `meka acp` under \
              their switches in a build with the mock provider; what they leave uncalled, \
              steps 4.2f to 4.9 call"
)]
pub(crate) mod catalog;
pub(crate) mod children;
#[allow(
    dead_code,
    reason = "called by the one-shot and the screen, and by `meka serve` and `meka acp` under \
              their switches in a build with the mock provider; what they leave uncalled, \
              steps 4.2f to 4.9 call"
)]
pub(crate) mod doors;
#[allow(
    dead_code,
    reason = "called by the one-shot and the screen, and by `meka serve` and `meka acp` under \
              their switches in a build with the mock provider; what they leave uncalled, \
              steps 4.2f to 4.9 call"
)]
pub(crate) mod edits;
#[allow(
    dead_code,
    reason = "called by the one-shot and the screen, and by `meka serve` and `meka acp` under \
              their switches in a build with the mock provider; what they leave uncalled, \
              steps 4.2f to 4.9 call"
)]
pub(crate) mod event;
#[allow(
    dead_code,
    reason = "called by the one-shot and the screen, and by `meka serve` and `meka acp` under \
              their switches in a build with the mock provider; what they leave uncalled, \
              steps 4.2f to 4.9 call"
)]
pub(crate) mod handle;
#[allow(
    dead_code,
    reason = "called by the one-shot and the screen, and by `meka serve` and `meka acp` under \
              their switches in a build with the mock provider; what they leave uncalled, \
              steps 4.2f to 4.9 call"
)]
pub(crate) mod history;
#[allow(
    dead_code,
    reason = "called by the one-shot and the screen, and by `meka serve` and `meka acp` under \
              their switches in a build with the mock provider; what they leave uncalled, \
              steps 4.2f to 4.9 call"
)]
pub(crate) mod login;
pub(crate) mod observer;
#[allow(
    dead_code,
    reason = "called by the one-shot and the screen, and by `meka serve` and `meka acp` under \
              their switches in a build with the mock provider; what they leave uncalled, \
              steps 4.2f to 4.9 call"
)]
pub(crate) mod process;
#[allow(
    dead_code,
    reason = "called by the one-shot and the screen, and by `meka serve` and `meka acp` under \
              their switches in a build with the mock provider; what they leave uncalled, \
              steps 4.2f to 4.9 call"
)]
pub(crate) mod prompt;
#[allow(
    dead_code,
    reason = "called by the one-shot and the screen, and by `meka serve` and `meka acp` under \
              their switches in a build with the mock provider; what they leave uncalled, \
              steps 4.2f to 4.9 call"
)]
pub(crate) mod schedules;
#[allow(
    dead_code,
    reason = "called by the one-shot and the screen, and by `meka serve` and `meka acp` under \
              their switches in a build with the mock provider; what they leave uncalled, \
              steps 4.2f to 4.9 call"
)]
pub(crate) mod session;
#[allow(
    dead_code,
    reason = "called by the one-shot and the screen, and by `meka serve` and `meka acp` under \
              their switches in a build with the mock provider; what they leave uncalled, \
              steps 4.2f to 4.9 call"
)]
pub(crate) mod sink;
#[allow(
    dead_code,
    reason = "called by the one-shot and the screen, and by `meka serve` and `meka acp` under \
              their switches in a build with the mock provider; what they leave uncalled, \
              steps 4.2f to 4.9 call"
)]
pub(crate) mod stream;
#[allow(
    dead_code,
    reason = "called by the one-shot and the screen, and by `meka serve` and `meka acp` under \
              their switches in a build with the mock provider; what they leave uncalled, \
              steps 4.2f to 4.9 call"
)]
pub(crate) mod tree;
#[allow(
    dead_code,
    reason = "called by the one-shot and the screen, and by `meka serve` and `meka acp` under \
              their switches in a build with the mock provider; what they leave uncalled, \
              steps 4.2f to 4.9 call"
)]
pub(crate) mod watcher;
