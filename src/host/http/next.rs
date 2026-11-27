//! `meka serve` on the runtime, built beside the host that serves today: what it sends a client,
//! translated from the runtime's events ([`frames`]). Nothing serves it yet; step 4.2d pipes the
//! runtime's subscriptions through it behind a switch, and the flip makes it the host.

pub(crate) mod frames;

#[cfg(test)]
mod tests;
