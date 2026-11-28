//! The hosts the binary holds: the interactive screen, the one-shot run and the ACP server. `meka
//! serve` is `meka_http`'s; what two or more hosts share is `meka_host`'s.
pub(crate) mod acp;
pub(crate) mod oneshot;
pub(crate) mod tui;
