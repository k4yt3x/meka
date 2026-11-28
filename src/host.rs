//! The hosts the binary holds: the interactive screen and the one-shot run. `meka acp` is
//! `meka_acp`'s and `meka serve` `meka_http`'s; what two or more hosts share is `meka_host`'s.
pub(crate) mod oneshot;
pub(crate) mod tui;
