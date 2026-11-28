//! The hosts: the interactive screen, the one-shot run, and the ACP and HTTP servers. What two or
//! more of them share is `meka_host`'s.
pub(crate) mod acp;
#[cfg(feature = "serve")]
pub(crate) mod http;
pub(crate) mod oneshot;
pub(crate) mod tui;
