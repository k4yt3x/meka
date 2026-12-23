//! Which profile serves a turn: the session's own, or one of its `fallbacks` while that one
//! cannot.
//!
//! A fallback is a substitution for one turn, never a repin. The session's row keeps naming its
//! profile, [`Agent::restore_named_profile`] puts it back when the turn ends, and the turn's row
//! records which profile served it. Both profiles sit in the published cell
//! ([`meka_provider::PublishedProfile`]): a worker spawned mid-turn binds to the named one, and
//! a repin ends the substitution. A profile that failed over is skipped at the start of later
//! turns for a cooldown the registry keeps ([`meka_provider::ProviderRegistry::is_unavailable`]),
//! so an outage is not probed on every turn; when every profile in the chain is skipped the named
//! one is tried anyway, because something has to probe. The breaker decides only where a turn
//! starts: a running turn whose profile fails moves to the next profile in its chain it has not
//! tried, breaker or not, so it fails only once every profile has refused it.

use std::sync::Arc;

use meka_base::{
    error::{MekaError, Result},
    ports::{EngineEvent, Notice},
};
use meka_provider::{
    CompletionRequest, ResolvedProfile, resolved_profile, retry::fallback_cooldown,
};
use tokio_util::sync::CancellationToken;

use super::{Agent, recovery::should_retry_provider_error};

impl Agent {
    /// The fallback serving now, when one is: `Some` while the published profile is not the
    /// session's own.
    pub(crate) fn serving_fallback(&self) -> Option<String> {
        self.cells.profile.serving_fallback()
    }

    /// Bind `fallback` for the rest of the turn, keeping the named profile to go back to.
    fn serve_from(&self, fallback: ResolvedProfile) {
        self.cells.profile.serve(&fallback);
    }

    /// Put the session's own profile back and forget which profiles the turn tried, at the end of
    /// whatever a fallback served.
    pub(crate) fn restore_named_profile(&self) {
        self.cells.profile.restore();
        meka_base::sync::lock(&self.profiles_tried).clear();
    }

    /// The profile the session names, whether or not a fallback is serving in its place.
    fn named_profile_name(&self) -> String {
        self.cells.profile.named().profile
    }

    /// At a turn's start: stay on the named profile, or when its breaker is open bind the first
    /// fallback whose breaker is closed. With every breaker open the named profile is tried
    /// anyway.
    pub(super) async fn bind_serving_profile(&self) {
        let named = self.named_profile_name();
        if !self.providers.is_unavailable(&named) {
            return;
        }
        for fallback in self.providers.fallbacks_of(&named) {
            if self.providers.is_unavailable(&fallback) {
                continue;
            }
            match resolved_profile(&self.providers, fallback.clone()).await {
                Ok(resolved) => {
                    tracing::warn!(
                        "profile '{named}' failed lately; this turn starts on '{fallback}'"
                    );
                    self.announce_fallback(&named, &fallback).await;
                    self.serve_from(resolved);
                    return;
                }
                Err(error) => {
                    tracing::warn!("fallback profile '{fallback}' cannot be built: {error}");
                }
            }
        }
    }

    /// After a request failed in a way the retry policy will not retry: open the failed profile's
    /// breaker and bind the next profile in the chain this turn has not tried, answering whether
    /// there was one. The breaker is not consulted here, only at a turn's start: the alternative
    /// at this point is failing the turn, so a turn asks each profile in its chain at most once,
    /// in order from the one that failed and wrapping round to the ones its start skipped, and
    /// fails only once every one of them has refused it. `content_started` keeps the guard the
    /// retry has, since a fallback re-sends the request the same way a retry does and must not
    /// double-emit either.
    pub(super) async fn fall_back(&self, error: &MekaError, content_started: bool) -> bool {
        if content_started || !error.is_profile_unavailable() {
            return false;
        }
        let failed = self.cells.profile.current().profile;
        self.providers
            .mark_unavailable(&failed, fallback_cooldown(error.resumes_after()));
        self.note_tried(&failed);
        let named = self.named_profile_name();
        let mut chain = vec![named.clone()];
        chain.extend(self.providers.fallbacks_of(&named));
        let failed_at = chain
            .iter()
            .position(|profile| *profile == failed)
            .unwrap_or(0);
        let untried: Vec<String> = {
            let tried = meka_base::sync::lock(&self.profiles_tried);
            chain
                .iter()
                .skip(failed_at + 1)
                .chain(chain.iter().take(failed_at))
                .filter(|profile| !tried.contains(profile))
                .cloned()
                .collect()
        };
        for candidate in untried {
            self.note_tried(&candidate);
            // The named profile is in the cell already; a fallback has to be built.
            let fallback = if candidate == named {
                None
            } else {
                match resolved_profile(&self.providers, candidate.clone()).await {
                    Ok(resolved) => Some(resolved),
                    Err(build_error) => {
                        tracing::warn!(
                            "fallback profile '{candidate}' cannot be built: {build_error}"
                        );
                        continue;
                    }
                }
            };
            tracing::warn!(
                "profile '{failed}' failed ({error}); this turn continues on '{candidate}'"
            );
            self.announce_fallback(&failed, &candidate).await;
            match fallback {
                Some(fallback) => self.serve_from(fallback),
                None => self.cells.profile.restore(),
            }
            return true;
        }
        if chain.len() > 1 {
            tracing::warn!(
                "every profile in the chain ({chain}) refused this turn; it fails on '{failed}'",
                chain = chain.join(", ")
            );
        }
        false
    }

    /// Remember that this turn sent its request to `profile`, so it is not asked twice.
    fn note_tried(&self, profile: &str) {
        let mut tried = meka_base::sync::lock(&self.profiles_tried);
        if !tried.iter().any(|tried| tried == profile) {
            tried.push(profile.to_string());
        }
    }

    async fn announce_fallback(&self, unavailable: &str, fallback: &str) {
        self.cells
            .events
            .emit(EngineEvent::Notice(Notice::warn(format!(
                "Profile '{unavailable}' is unavailable; this turn runs on '{fallback}'."
            ))))
            .await;
    }

    /// Run [`meka_provider::Provider::complete`] under the same retry policy a streamed turn
    /// gets, so one transient 429 mid-compaction is not terminal, and with the same fallback when
    /// the retries are spent. The provider is read per attempt, so a fallback bound by one
    /// attempt is what the next one sends to. Each attempt asks as the session's turns do:
    /// streamed when the session streams, whole when it does not (see
    /// [`CompletionRequest::streaming`]).
    ///
    /// `content_started` is `false` by construction: nothing is shown, so a retry cannot
    /// double-emit. `cancellation` gates the *waits*, as the loops in `run_streaming` and
    /// `run_turn` do, or a `Retry-After` could hold Ctrl+C for a minute; `attempt_cancellation`
    /// gates the request itself, and the two differ on purpose. The checkpoint, and the summarizer
    /// of every compaction but one a person asked for, hand their token to both, so a stop drops a
    /// reply still being waited on. The summarizer of a compaction a person asked for hands
    /// `attempt_cancellation` a token nothing fires: a canceled token there means the checkpoint
    /// was interrupted and `compact_session` has fallen back to `summarize_via_provider`, the
    /// tier that guarantees the window shrinks, so refusing to send would leave a `/compact` the
    /// user just pressed Ctrl+C on with the window as full as before.
    /// `a_stop_during_the_summary_of_a_compaction_a_person_asked_for_does_not_cut_it` pins it.
    ///
    /// Answers with the reply and, where a fallback served it, the tools that request carried in
    /// place of `request`'s own, which its calls are held to.
    pub(super) async fn complete_with_retry(
        &self,
        what: &str,
        request: CompletionRequest<'_>,
        // The tools to send once a fallback binds another profile, whose wire may carry another
        // set, or carry its deferred tools another way; `None` for a request that carries none.
        rebuild: Option<&(dyn Fn() -> super::turn::RequestTools + Sync)>,
        cancellation: &CancellationToken,
        attempt_cancellation: &CancellationToken,
    ) -> Result<(meka_provider::Completion, Option<super::turn::RequestTools>)> {
        let mut started = tokio::time::Instant::now();
        let mut retries = 0_u32;
        let mut rebuilt: Option<super::turn::RequestTools> = None;
        loop {
            let provider: Arc<dyn meka_provider::Provider> = self.provider();
            let attempt = match &rebuilt {
                Some(tools) => CompletionRequest {
                    tools: &tools.active.definitions,
                    deferred_tools: &tools.active.deferred_definitions,
                    ..request.clone()
                },
                None => request.clone(),
            }
            .streaming(self.options.streaming);
            match provider
                .complete(attempt, attempt_cancellation.clone())
                .await
            {
                Ok(completed) => {
                    self.providers.mark_available(&self.profile());
                    return Ok((completed, rebuilt));
                }
                Err(error) => {
                    let Some(delay) =
                        should_retry_provider_error(&error, false, retries, started.elapsed())
                    else {
                        // The profile's retries are spent; a fallback starts the sequence over
                        // on a budget of its own.
                        if self.fall_back(&error, false).await {
                            started = tokio::time::Instant::now();
                            retries = 0;
                            rebuilt = rebuild.map(|rebuild| rebuild());
                            continue;
                        }
                        return Err(self.attribute_overflow(error, request.messages));
                    };
                    let ceiling = meka_provider::retry::MAX_PROVIDER_RETRIES;
                    tracing::warn!(
                        "{what} failed transiently (attempt {attempt}/{ceiling}), retrying in {delay:?}: \
                         {error}",
                        attempt = retries + 1
                    );
                    tokio::select! {
                        _ = tokio::time::sleep(delay) => {}
                        _ = cancellation.cancelled() => return Err(MekaError::Interrupted),
                    }
                    retries += 1;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;
