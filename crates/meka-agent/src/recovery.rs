//! What a turn does when the provider rejects or fails: the degrade tiers, the content rewrites
//! each tier applies, and the retry policy.

use meka_base::conversation::CompactionTrigger;
use meka_tools::session::CompactRequest;

use super::*;

/// What a turn is willing to destroy of its own content in order to get a request accepted, least
/// damaging first. A tier that failed is undone before the next is tried, and running off the end
/// fails the turn.
///
/// Ordered, not alternatives: [`DegradeTier::Attachments`] removes only what a text-only
/// conversation never had, and [`DegradeTier::ToolExchanges`] destroys the turn's work product, so
/// it is tried only once the cheap answer has failed. The walk resets on every accepted request
/// and on every compaction ([`TurnRecovery::note_request_accepted`]), so it is spent once per
/// stretch of consecutive failure, not once per turn. Each entry is a whole retry sequence of
/// [`meka_provider::retry::MAX_PROVIDER_RETRIES`] + 1 attempts, which is why the list is short.
/// `run_turn_degrades_rejected_content_and_continues` and
/// `a_degrade_that_does_not_help_restores_the_content_and_keeps_the_error` pin the walk.
pub(super) const DEGRADE_TIERS: [DegradeTier; 2] =
    [DegradeTier::Attachments, DegradeTier::ToolExchanges];
/// What [`TurnRecovery::suspect_floor`] becomes once a compaction has rewritten the conversation:
/// the whole of it is suspect.
///
/// A compaction replaces the conversation wholesale and stamps [`LAST_ACCEPTED_UNKNOWN`]: no
/// length recorded against the old shape addresses anything in the new one, so nothing in it is
/// known-accepted, and zero is the only floor that says the same. The post-compaction
/// `messages.len()` would claim the opposite, and the clamp in `repair_rejected_content` would then
/// read an empty suspect window and leave the degrade-and-retry silently inert.
///
/// The cost is reach: index 0 is the summary, plain text no tier touches, but the verbatim tail
/// after it came from earlier turns, so a degrade here can empty a tool exchange this turn did not
/// create. That is the same reach the cross-turn `last_accepted_len` already has, and it is undone
/// unless the retry carrying it succeeds.
pub(super) const SUSPECT_FLOOR_AFTER_REWRITE: usize = 0;
/// How far [`degrade_rejected_content`] goes when rewriting the content a request was rejected for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DegradeTier {
    /// Replace non-text content (a tool result's images, a message's own attachments) with a
    /// note, leaving the surrounding `tool_use` / `tool_result` structure untouched.
    Attachments,
    /// Empty the turn's tool exchanges where they stand: the call keeps its name and identity and
    /// loses its arguments, which move into the result that reports it. Everything
    /// [`Self::Attachments`] removes goes too, since a turn arrives here by having that tier
    /// undone.
    ///
    /// Reaches content [`Self::Attachments`] cannot. A tool result is usually text, and a provider
    /// that rejects one (a body it cannot encode, a filter, sheer size) leaves nothing for the
    /// first tier to remove, so without a later tier the turn dies with the rejected text still
    /// committed and every later turn re-sends it. This also reaches the arguments, which no tier
    /// that preserves the call can: a `tool_use` the provider objects to is repaired only by
    /// ceasing to be one.
    ToolExchanges,
}
/// What the user is told when a request goes again without the conversation's Claude thinking,
/// after Claude rejected a signature: the view changes, the record keeps the thinking. A
/// compaction's own copies say nothing: they are thrown away after, and the view keeps its
/// thinking.
pub(super) const THINKING_RETRY_NOTICE: &str =
    "Claude rejected a thinking signature; retrying without the conversation's thinking.";
/// What the user is told when the first request since the session switched from `previous` is
/// rejected, or refused by Meka as `refuser` says. It names no command, since every surface
/// compacts its own way and a one-shot run has none.
pub(super) fn switch_rejected_notice(previous: &str, refuser: Refuser) -> String {
    let verdict = match refuser {
        Refuser::Provider => "rejected",
        Refuser::Meka => "refused",
    };
    format!(
        "The first request since switching from profile '{previous}' was {verdict}; switch back, \
         compact the session, then switch again."
    )
}
/// Who would not take a request whose failure is a verdict on its body: the provider, which read
/// it and rejected it, or Meka, which refused to send it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Refuser {
    Provider,
    Meka,
}
impl Refuser {
    /// Who passed the verdict `error` is, `None` when it is none: an outage says nothing about
    /// the body.
    pub(super) fn of(error: &MekaError) -> Option<Self> {
        match error {
            MekaError::InvalidRequest(_) => Some(Self::Provider),
            MekaError::RequestTooLarge(_) => Some(Self::Meka),
            _ => None,
        }
    }
}
/// Tell the user a degrade the turn announced was put back and no other follows: the content is
/// in the session again, and every later request carries it.
pub(super) async fn say_the_content_is_back(agent: &Agent) {
    agent
        .cells
        .events
        .emit(EngineEvent::Notice(meka_base::ports::Notice::warn(
            "The content this turn added is back in the session; if the next turn fails the same \
             way, rewind the session."
                .to_string(),
        )))
        .await;
}
/// Sentinel for [`Agent::last_accepted_len`] before any request has come back 2xx, and after a
/// compaction rewrites the conversation and makes earlier lengths incomparable.
pub(super) const LAST_ACCEPTED_UNKNOWN: usize = usize::MAX;
/// Sentinel for [`Agent::compaction_generation`] before it has been read from the database.
pub(super) const GENERATION_UNKNOWN: u64 = u64::MAX;
/// Everything a turn has to remember in order to recover from a round that went wrong.
///
/// One struct with one method per recovery path because the fields are not independent: an
/// emergency compaction has to invalidate the pending repair and move the floor a later rejection
/// is allowed to blame, a repair is only undoable by the round that proves it wrong, and the
/// withdrawal at the end of the turn is only safe while the log still measures what it measured
/// before the first provider call.
pub(super) struct TurnRecovery {
    /// Where this turn's additions begin, captured before the prompt is appended so the user
    /// message (which may carry attached images) is inside the window a rejection can blame.
    ///
    /// Reset to [`SUSPECT_FLOOR_AFTER_REWRITE`] by every compaction, because a number counted
    /// against the conversation the compaction replaced does not address any message in the one it
    /// produced.
    pub(super) suspect_floor: usize,
    /// The log's length with this turn's prompt on the end and nothing after it. A withdrawal is
    /// only safe while it still reads this, so it is captured up front rather than reconstructed
    /// later: every way the turn can move on from its prompt (an assistant reply, a tool round,
    /// either compaction, a repair, the thinking-only nudge) goes through the event log and moves
    /// this number. Inspecting the materialized tail instead is not equivalent, because
    /// a compaction summary and a nudge are both plain `User` messages that look exactly like
    /// a prompt from the outside.
    pub(super) prompt_only_events: usize,
    /// What becomes of the prompt if the turn ends unanswered: the input's own answer at open,
    /// and [`meka_base::conversation::PromptRetention::Keep`] once an interrupt has landed a
    /// background outcome on the prompt, since the save that joined it stamped the row delivered
    /// and the message is the report's only copy. The one place the answer is held, read where
    /// the turn ends.
    pub(super) retention: meka_base::conversation::PromptRetention,
    /// Bounds the emergency compact-and-retry on a [`MekaError::ContextOverflow`] so a request
    /// that stays too large after one compaction fails cleanly instead of looping.
    pub(super) overflow_retries: u32,
    /// Bounds the compactions this turn honors on the agent's own request, the way
    /// [`Self::overflow_retries`] bounds the emergency one. Counted per turn rather than per
    /// session: asking again on the next turn is a fresh decision, and refusing it there would
    /// leave a long session unable to compact on purpose at all.
    pub(super) requested_compactions: u32,
    /// A compaction has answered the current crossing of the ceiling, so the between-rounds check
    /// stays quiet until a measurement shows the context under the line again. A turn whose own
    /// rounds are past the ceiling gets nothing back from a second pass, and without this every
    /// round after the first would pay for one; the rejection recovery remains the last resort.
    pub(super) ceiling_compacted: bool,
    /// Consecutive checklist nudges since the last tool round, what the cap counts. A tool round
    /// resets it: whatever the model did with its tools, it was not the stall the cap exists for.
    pub(super) checklist_nudges: u32,
    /// Every checklist nudge this turn, which nothing resets: the bound on a model that puts a
    /// tool round between every two.
    pub(super) checklist_nudges_this_turn: u32,
    /// The words this turn is answering, handed to every compaction the loop runs so a summary
    /// that takes the prompt quotes it as the user wrote it.
    pub(super) request_in_flight: Option<String>,
    /// How many entries of [`DEGRADE_TIERS`] this turn has already spent, so a tier that failed is
    /// not tried again and the turn runs out of ideas after the last one. Bounds the
    /// degrade-and-retry the way [`Self::overflow_retries`] bounds the compact-and-retry, but
    /// counts positions in an ordered list rather than attempts, because which tier is next is the
    /// whole state a repair needs to carry.
    pub(super) tiers_tried: usize,
    /// A repair applied to the in-memory conversation but not yet proven good by a 2xx, so not yet
    /// persisted. Dropped back into the log on success, undone on a second rejection.
    pub(super) pending_repair: Option<meka_base::conversation::Event>,
    /// Whether [`Self::remove_rejected_thinking`] has been tried since the last accepted request,
    /// so a removal the provider rejected anyway is not tried again. Whether one is riding the
    /// request in flight is read off [`Self::pending_repair`] instead, which cannot disagree.
    pub(super) thinking_removal_tried: bool,
    /// Whether this turn's prompt is on disk. True from the start when the eager persist before
    /// the first provider call succeeded; otherwise the lazy path retries it against the first
    /// response.
    pub(super) user_saved: bool,
    /// The inbox items the prompt carries, stamped appended by whichever write persists it and
    /// offered again by a withdrawal, so the two facts move together.
    pub(super) inbox_ids: Vec<Uuid>,
    /// Set once the model has been nudged for a user-visible response this turn, so the recovery
    /// fires at most once and can't loop (see [`should_nudge_thinking_only`]).
    pub(super) thinking_only_nudged: bool,
    /// Whether this turn has already spent its `meka_provider::retry::OUTAGE_REPRIEVE`: the
    /// one wait-and-re-send-unchanged that separates a provider having a moment from a
    /// provider that cannot handle this body. Once per turn, on the first rejection that could
    /// be either, because a second would only re-measure what the first already answered.
    pub(super) outage_reprieve_used: bool,
}
impl TurnRecovery {
    /// Compact and retry after the provider reported an overflow the local pre-send estimate missed
    /// (it under-counts, having no view of tool schemas). Returns the overflow the turn should fail
    /// with when the compaction itself failed, since re-sending would be rejected identically, and
    /// the compaction's own ending when a stop ended it or it found nothing left of the opening.
    ///
    /// Any pending repair is undone *before* the compaction, not dropped after it. A
    /// [`meka_base::conversation::Event::Repair`] is position-relative, so one persisted after the
    /// new `CompactBoundary` truncates the wrong messages on the next load; an overflow says
    /// nothing about whether the degraded content was to blame, so summarizing it into the boundary
    /// would make an unproven loss permanent; and a failed compaction returns before any reset
    /// runs, so an applied repair would be stranded in memory. Every position and
    /// [`Self::tiers_tried`] then reset, having been measured against a conversation that no longer
    /// exists. `a_failed_emergency_compaction_still_restores_the_degraded_content` and
    /// `an_overflow_it_can_compact_away_is_compacted_and_retried_once` pin both halves.
    pub(super) async fn recover_from_context_overflow(
        &mut self,
        agent: &Agent,
        messages: &mut Conversation,
        cancellation: &CancellationToken,
        reason: String,
    ) -> Result<()> {
        self.overflow_retries += 1;
        tracing::warn!("provider reported context overflow; compacting and retrying ({reason})");
        let prompt_was_unsaved = !self.user_saved;
        self.undo_rejected_repair(messages);
        if let Err(compact_error) = agent
            .compact_session(
                messages,
                CompactRequest::new(CompactionTrigger::Emergency)
                    .answering(self.request_in_flight.clone()),
                cancellation.clone(),
            )
            .await
        {
            // An interrupt is not an overflow: relabeling it would answer a user who pressed stop
            // with "the conversation exceeds the model's context window", and under `serve` with
            // a 502 `/errors/context-overflow`. Nor is an opening the compaction found nothing
            // left of, every item it read taken back before any save took it: the turn ends as
            // one that opened on nothing.
            if matches!(
                compact_error,
                MekaError::Interrupted | MekaError::EmptyPrompt
            ) {
                return Err(compact_error);
            }
            tracing::warn!("emergency compaction failed: {compact_error}");
            return Err(MekaError::ContextOverflow(reason));
        }
        self.after_conversation_rewrite();
        self.ceiling_compacted = true;
        if prompt_was_unsaved {
            // The rewrite carried the prompt to disk where the eager save could not, and with it
            // the items it holds; the stamp follows, as it does after a proactive compaction.
            if let Err(error) = agent
                .journal
                .stamp_appended_after_rewrite(&self.inbox_ids)
                .await
            {
                tracing::warn!("failed to stamp inbox items after the compaction: {error}");
            }
        }
        Ok(())
    }

    /// Re-anchor the turn against a conversation a compaction just replaced.
    ///
    /// Every number below addresses the *old* conversation, so leaving any of them costs the rest
    /// of the turn: the degrade-and-retry would measure itself against messages that are gone.
    ///
    /// Deliberately absent: `prompt_only_events`, whose staleness is exactly what stops a
    /// withdrawal from firing against a rewritten log, and `overflow_retries`, which bounds the
    /// emergency retry per turn and must survive a compaction to do that.
    ///
    /// Absent for a different reason: `pending_repair`. Every caller sits where it is already
    /// `None`: the overflow path undoes it first, and the tool loop's two compactions, the agent's
    /// request and the check against the ceiling, run after `persist_vindicated_repair` has taken
    /// it. A caller placed before a 2xx would need to undo the repair itself; this does not, and
    /// would otherwise leave the log describing a conversation the compaction replaced.
    ///
    /// Present although it is not a position: `user_saved`. The rewrite persisted the prompt, in
    /// the kept tail or inside the boundary's summary, so the lazy save on the 2xx would write a
    /// second copy after the boundary, and the failure arm's `pop_unsaved` would take from memory
    /// a message the store keeps.
    pub(super) fn after_conversation_rewrite(&mut self) {
        self.suspect_floor = SUSPECT_FLOOR_AFTER_REWRITE;
        self.tiers_tried = 0;
        self.thinking_removal_tried = false;
        self.user_saved = true;
    }

    /// Retry without the conversation's Claude thinking, after the provider rejected the signature
    /// of a thinking block sent back. Returns whether there was any to remove.
    ///
    /// Claude binds each block to the conversation ahead of it: the system prompt, the tool set
    /// and every earlier message. That conversation changes under a live session (a tool joining
    /// or leaving the declared set, a compaction's verbatim tail, a degraded result), and an
    /// account that enforces the check rejects every later request carrying a block from before
    /// the change. Nothing the degrade tiers reach is to blame, so without this the session fails
    /// every turn from then on. A conversation with no thinking has nothing to check, and the
    /// blocks produced after the removal are bound to the conversation as it is now sent. One
    /// repair rides a request at a time, so a request that also carries content the provider
    /// rejects fails whichever it checks first, as it did before.
    ///
    /// Everything since the last compaction, not only this turn: the rejected block can be anywhere
    /// in it. Applied as the pending repair, an [`meka_base::conversation::Event::Unsign`], so the
    /// 2xx that vindicates it persists it and a resume sends what was accepted, and a rejected
    /// retry puts the thinking back.
    pub(super) fn remove_rejected_thinking(&mut self, messages: &mut Conversation) -> bool {
        if self.thinking_removal_tried {
            return false;
        }
        let carrying = messages
            .as_slice()
            .iter()
            .filter(|message| message.carries_claude_thinking())
            .count();
        let Some(event) = messages.unsign_thinking() else {
            return false;
        };
        // The turn's notice is what the user reads; a warning beside it says the same twice.
        tracing::debug!(
            "provider rejected a thinking block's signature; retrying without the thinking of \
             {carrying} message(s)"
        );
        self.thinking_removal_tried = true;
        self.pending_repair = Some(event);
        true
    }

    /// Degrade the content appended since the last accepted request and retry, after the provider
    /// rejected the request in a way the content could explain.
    ///
    /// Retrying it unchanged is pointless (a rejection earned by the body is deterministic on the
    /// body), and failing outright is worse than it looks: the content is already committed to the
    /// session, so every later request carries it and dies the same way, leaving the session
    /// unusable until somebody rewinds it by hand. The model is told what happened through the tool
    /// result it is already equipped to read.
    ///
    /// Walks [`DEGRADE_TIERS`] from wherever the turn left off, taking the first tier that finds
    /// something to change. Skipping rather than failing on a tier with nothing to do matters:
    /// a turn whose rejected content is all text has no attachments to strip, and spending a round
    /// trip to discover that would just delay the tier that can actually help.
    ///
    /// Returns `rejection` verbatim when no tier finds anything, which means the complaint was
    /// never about content: a `max_tokens` over the model's ceiling, an unknown header, a bad
    /// `tool_choice`. Verbatim rather than reclassified, because the turn's failure is still the
    /// provider's: relabeling a 500 as [`MekaError::InvalidRequest`] would have the HTTP surface
    /// answer 4xx for an upstream fault.
    pub(super) async fn repair_rejected_content(
        &mut self,
        agent: &Agent,
        messages: &mut Conversation,
        rejection: MekaError,
        cancellation: &CancellationToken,
    ) -> Result<()> {
        let reason = rejection.to_string();
        // A spent 5xx's verdict, the one other failure that reaches here, is the provider's.
        let refuser = Refuser::of(&rejection).unwrap_or(Refuser::Provider);
        let suspect_start = match agent
            .last_accepted_len
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            // Clamped like the arm below, and for a sharper reason: `suspect_floor` is captured
            // before this turn's message is appended and is *not* reset by a proactive compaction,
            // which can leave it pointing past the end of a conversation that has just collapsed to
            // a summary. Compaction also sets `last_accepted_len` to `LAST_ACCEPTED_UNKNOWN`, so
            // this is the arm a post-compaction rejection takes, and without the clamp the suspect
            // range would start past the end.
            LAST_ACCEPTED_UNKNOWN => self.suspect_floor.min(messages.len()),
            accepted => accepted.min(messages.len()),
        };
        let suspect = messages.as_slice().get(suspect_start..).unwrap_or_default();
        let Some((tier_index, tier, degraded)) = DEGRADE_TIERS
            .iter()
            .enumerate()
            .skip(self.tiers_tried)
            .find_map(|(index, tier)| {
                degrade_rejected_content(suspect, &reason, *tier, refuser)
                    .map(|degraded| (index, *tier, degraded))
            })
        else {
            // Only once a tier has actually been spent, which is what makes this a report rather
            // than a guess: the turn degraded real content, was rejected anyway, and has just put
            // that content back where every later turn will re-send it. With no tier spent the
            // complaint was about the request and not its contents (a `max_tokens` over the
            // ceiling, an unknown header), and pointing at a rewind would send the user to delete
            // a turn that is not the problem.
            if self.tiers_tried > 0 {
                say_the_content_is_back(agent).await;
            }
            return Err(rejection);
        };
        // A tier has found something to destroy. *Now* spend the one wait that can tell a provider
        // having a moment from a provider that will not take this body, since this is the first
        // point at which the answer costs anything: a turn with nothing to degrade would fail
        // either way, and making it wait first would buy the user eight seconds of nothing.
        //
        // Returning `Ok` without touching `tiers_tried` or the conversation sends the caller back
        // round the loop, which re-sends the request exactly as it stood.
        if self
            .take_outage_reprieve(agent, &rejection, cancellation)
            .await
        {
            return Ok(());
        }
        self.tiers_tried = tier_index + 1;
        let replaced_count = messages.len() - suspect_start;
        tracing::warn!(
            "{refuser:?} would not take the request; degrading {replaced_count} message(s) \
             appended since the last accepted one ({tier:?}) and retrying ({reason})"
        );
        let would_not_take = match refuser {
            Refuser::Provider => "The provider would not take this turn's content",
            Refuser::Meka => "Meka refused to send this turn's content",
        };
        agent
            .cells
            .events
            .emit(EngineEvent::Notice(meka_base::ports::Notice::warn(
                // Says what Meka did, not why the provider did what it did: on the 5xx path the
                // provider judged nothing, and this is the turn's last guess at the cause.
                //
                // No provider body here: `reason` is the verbatim rejection text, and this notice
                // reaches the screen and ACP as well as `serve`, where `[serve]
                // relay_provider_errors` does not apply. The full text is on the
                // `warn!` above.
                //
                // `--format json`, not the default: the markdown writer drops
                // `ContentBlock::Image` outright, which is precisely the content
                // `DegradeTier::Attachments` takes.
                format!(
                    "{would_not_take}; retrying without some of it (`meka session export --format \
                     json` keeps the original)."
                ),
            )))
            .await;
        self.pending_repair = Some(messages.replace_tail(replaced_count, degraded));
        Ok(())
    }

    /// Wait once, then re-send the request unchanged, for a rejection that might be an outage
    /// rather than a verdict on the content. Returns whether the caller should do that instead of
    /// degrading.
    ///
    /// Granted only for the [`MekaError::RetryableProvider`] shape, and once per stretch of
    /// consecutive failure: a request the provider accepts makes it available again, because the
    /// next rejection is then about content the first wait never weighed. A
    /// [`MekaError::InvalidRequest`] is the provider stating that it read the body and would not
    /// take it, which no amount of waiting changes, so that path degrades immediately.
    ///
    /// A spent retry budget has two readings and the loop cannot see which it has:
    /// `rejection_may_blame_content` admits a 5xx on a completion because a gateway reports its own
    /// decoder's exception that way, but so does a gateway that is merely overloaded, and the retry
    /// sequence is two attempts across three seconds of backoff, which an ordinary burst outlasts.
    /// Degrading on the wrong reading is not a wasted round trip: the degraded retry succeeds
    /// because the outage ended, and [`Self::persist_vindicated_repair`] writes the content loss
    /// to the store as proven-good.
    ///
    /// The sleep races the turn's cancellation token, and a canceled wait still returns `true`:
    /// the loop head is where interruption is answered, and sending control back there is how this
    /// stays out of that decision.
    pub(super) async fn take_outage_reprieve(
        &mut self,
        agent: &Agent,
        error: &MekaError,
        cancellation: &CancellationToken,
    ) -> bool {
        let MekaError::RetryableProvider {
            server_error_on_completion: true,
            retry_after,
            ..
        } = error
        else {
            return false;
        };
        if self.outage_reprieve_used {
            return false;
        }
        self.outage_reprieve_used = true;
        // The same hint the retry layer already obeyed twice: waiting less than the provider asked
        // for, on the one decision that removes content, would answer the question with the least
        // evidence.
        let delay = meka_provider::retry::outage_reprieve(*retry_after);
        tracing::warn!(
            "provider failed every retry ({error}); waiting {delay:?} and re-sending unchanged before \
             degrading this turn's content"
        );
        agent
            .cells
            .events
            .emit(EngineEvent::Notice(meka_base::ports::Notice::warn(
                format!(
                    "The provider failed every retry; waiting {}s and re-sending unchanged before \
                     removing anything from this turn.",
                    delay.as_secs()
                ),
            )))
            .await;
        tokio::select! {
            _ = tokio::time::sleep(delay) => {}
            _ = cancellation.cancelled() => {}
        }
        true
    }

    /// Put back what [`Self::repair_rejected_content`] degraded or
    /// [`Self::remove_rejected_thinking`] took, after the retry carrying it was rejected too.
    ///
    /// The repair was therefore not the fix, and the conversation is left byte-identical to before
    /// the attempt: the cost of guessing wrong has to be one round trip, never a destroyed tool
    /// result. [`Self::tiers_tried`] and [`Self::thinking_removal_tried`] deliberately survive, so
    /// the next attempt measures the *next* tier against the conversation this one restored rather
    /// than re-running the one just disproved.
    ///
    /// Called on every failing exit from the round, not only the ones another tier can answer.
    /// A repair the turn then dies on was never vindicated, and leaving it applied in memory while
    /// [`Self::persist_vindicated_repair`] never runs would leave that session's conversation
    /// disagreeing with its own store until the process ends.
    ///
    /// Returns whether what it put back was a degrade, which the user was told of: a way out of
    /// the turn says it is back ([`Self::undo_rejected_repair_leaving`]), and a next tier tells of
    /// its own.
    pub(super) fn undo_rejected_repair(&mut self, messages: &mut Conversation) -> bool {
        let degrade = matches!(
            self.pending_repair,
            Some(meka_base::conversation::Event::Repair { .. })
        );
        if self.pending_repair.take().is_some() && messages.pop_repair() {
            tracing::warn!(
                "the repaired request did not satisfy the provider; restored it unchanged"
            );
            return degrade;
        }
        false
    }

    /// [`Self::undo_rejected_repair`] on a way out of the turn, which says a degrade it put back,
    /// as the notice that announced the degrade said the turn was retrying without it.
    pub(super) async fn undo_rejected_repair_leaving(
        &mut self,
        agent: &Agent,
        messages: &mut Conversation,
    ) {
        if self.undo_rejected_repair(messages) {
            say_the_content_is_back(agent).await;
        }
    }

    /// Put back a repair the provider never judged, because the request carrying it was dropped
    /// before an answer came. Unlike [`Self::undo_rejected_repair`], the repair is not counted as
    /// tried: nothing disproved it, and the next rejection should try it again rather than skip to
    /// the tier after and destroy more than it had to.
    pub(super) fn unjudge_repair(&mut self, messages: &mut Conversation) {
        let thinking_removal = matches!(
            self.pending_repair,
            Some(meka_base::conversation::Event::Unsign)
        );
        if self.pending_repair.take().is_some() && messages.pop_repair() {
            if thinking_removal {
                self.thinking_removal_tried = false;
            } else {
                self.tiers_tried = self.tiers_tried.saturating_sub(1);
            }
        }
    }

    /// Forget what this turn has already tried, because the provider just accepted a request.
    ///
    /// Each of these exists to stop a turn re-running a recovery that has already been disproved,
    /// and a 2xx is what disproves the disproof. Keyed on acceptance rather than on a vindicated
    /// repair because when the outage reprieve does its job no repair was ever applied, so there
    /// is nothing to vindicate, and the reprieve would stay spent for the rest of the turn. It also
    /// covers a tier applied, undone, and then followed by a successful unchanged re-send, which
    /// leaving it counted would skip on the next rejection.
    ///
    /// This cannot loop: every reset costs a round trip the provider accepted, so it happens only
    /// as often as the turn makes real progress, which the tool loop already bounds.
    pub(super) fn note_request_accepted(&mut self) {
        self.tiers_tried = 0;
        self.thinking_removal_tried = false;
        self.outage_reprieve_used = false;
    }

    /// Persist the repair a 2xx has just vindicated.
    ///
    /// Ordering carries the correctness: [`meka_base::conversation::Event::Repair`] replaces the
    /// *trailing* messages on replay and [`meka_base::conversation::Event::Unsign`] changes every
    /// message ahead of it, so this runs after the prompt is guaranteed on disk and before
    /// anything else is appended, or a row written in between would be swallowed or stripped
    /// instead. A failed write still leaves the in-memory conversation repaired, so the turn
    /// completes and later turns send it repaired, since a repair changes no message count and is
    /// no reason to reload. A reload a later failed save forces reads the rejected content back,
    /// and the turns after it may degrade it again from where it differs (`unaccepted_from`); a
    /// resume reads it back outside every turn's window, and the session then needs a rewind past
    /// it.
    ///
    /// [`Self::tiers_tried`] resets, because a vindicated tier was not spent, it was right:
    /// leaving it counted would make a second rejection in the same turn (over an image a later
    /// `file_read` returned, which `Attachments` reaches) jump straight to `ToolExchanges` and
    /// destroy the tool result whole. The bound the counter exists for is unaffected: a reset
    /// costs a 2xx.
    pub(super) async fn persist_vindicated_repair(&mut self, agent: &Agent, session_id: Uuid) {
        if let Some(event) = self.pending_repair.take()
            && let Err(error) = agent.save_event(session_id, &event).await
        {
            tracing::warn!("failed to persist content repair: {error}");
        }
    }

    /// Persist the turn's prompt when the eager write before the first provider call failed.
    ///
    /// Runs against the turn's first response, so the prompt reaches disk before any row that
    /// replays after it. A second failure fails the turn: nothing later is worth persisting on top
    /// of a stored conversation whose opening message is missing.
    pub(super) async fn ensure_prompt_saved(
        &mut self,
        agent: &Agent,
        session_id: Uuid,
        prompt: &Message,
    ) -> Result<()> {
        if self.user_saved {
            return Ok(());
        }
        agent
            .save_unsaved_prompt(session_id, prompt, &self.inbox_ids)
            .await?;
        self.user_saved = true;
        agent.in_ledger(crate::ledger::TurnLedger::prompt_saved);
        Ok(())
    }

    /// Ask once for a user-visible response after a turn that made no tool call and produced only
    /// thinking (or nothing at all), which would otherwise end silently.
    ///
    /// The nudge is appended after the assistant message so the request does not end on the
    /// thinking-only turn: the Claude encoder strips trailing thinking only from an assistant
    /// message a request ends on, so keeping it non-last preserves its thinking block on the retry
    /// request.
    ///
    /// Memory moves only once the pair is on disk. The two are one unit, and a save that fails
    /// ends the turn: appending first would leave the reasoning in the conversation with nothing
    /// behind it in the store.
    pub(super) async fn nudge_thinking_only(
        &mut self,
        agent: &Agent,
        session_id: Uuid,
        messages: &mut Conversation,
        reply: &meka_base::conversation::RecordedMessage,
    ) -> Result<()> {
        self.append_nudge(
            agent,
            session_id,
            messages,
            reply,
            meka_base::conversation::NudgeKind::VisibleReply,
            meka_base::conversation::THINKING_ONLY_NUDGE.to_string(),
            None,
        )
        .await?;
        self.thinking_only_nudged = true;
        tracing::info!("thinking-only response (no visible text); nudging once");
        Ok(())
    }

    /// Answer a reply that stopped with `open` checklist items by appending `nudge` after it, as
    /// one unit with the reply for the reason [`Self::nudge_thinking_only`] gives. Counted here,
    /// against the cap, so a caller cannot nudge without counting.
    pub(super) async fn nudge_checklist(
        &mut self,
        agent: &Agent,
        session_id: Uuid,
        messages: &mut Conversation,
        reply: &meka_base::conversation::RecordedMessage,
        nudge: String,
        open: usize,
    ) -> Result<()> {
        let said = meka_base::ports::Notice::checklist_nudged(
            open,
            self.checklist_nudges.saturating_add(1),
            super::CHECKLIST_NUDGE_LIMIT,
        );
        self.append_nudge(
            agent,
            session_id,
            messages,
            reply,
            meka_base::conversation::NudgeKind::Checklist,
            nudge,
            Some(said),
        )
        .await?;
        self.checklist_nudges = self.checklist_nudges.saturating_add(1);
        self.checklist_nudges_this_turn = self.checklist_nudges_this_turn.saturating_add(1);
        let in_a_row = self.checklist_nudges;
        let this_turn = self.checklist_nudges_this_turn;
        let limit = super::CHECKLIST_NUDGE_LIMIT;
        tracing::info!(
            "the reply left checklist items open; nudging ({in_a_row} of {limit}, {this_turn} this \
             turn)"
        );
        Ok(())
    }

    /// Append `reply` and the nudge that answers it as one unit, with what arrived while the reply
    /// was written riding behind the nudge: a nudge round is a round boundary like a tool round's
    /// results, and reads what arrived the same way. Memory moves only once the pair is on disk,
    /// for the reason the thinking-only nudge gives, and the nudge is announced after, with `said`,
    /// the line a host says of it, ahead of what rode behind it, in the order the message holds
    /// them.
    #[allow(clippy::too_many_arguments)]
    async fn append_nudge(
        &mut self,
        agent: &Agent,
        session_id: Uuid,
        messages: &mut Conversation,
        reply: &meka_base::conversation::RecordedMessage,
        kind: meka_base::conversation::NudgeKind,
        text: String,
        said: Option<meka_base::ports::Notice>,
    ) -> Result<()> {
        let mut arrivals = agent.take_arrivals(session_id, &self.inbox_ids).await;
        // Built again without an item taken back between the boundary's read and the save, which
        // the save refuses to carry: the nudge stands whatever rides behind it.
        let nudge = loop {
            let mut nudge = Message::nudge_message(kind, text.clone());
            nudge.content.extend(arrivals.blocks());
            let carried = agent
                .save_carrying(
                    session_id,
                    vec![
                        meka_store::RecordedEvent {
                            event: meka_base::conversation::Event::Append(reply.message.clone()),
                            reply: reply.reply.clone(),
                        },
                        meka_base::conversation::Event::Append(nudge.clone()).into(),
                    ],
                    &arrivals,
                )
                .await?;
            match carried {
                super::turn::Carried::Saved => break nudge,
                super::turn::Carried::TakenBack(taken_back) => arrivals.without(&taken_back)?,
            }
        };
        messages.append(reply.message.clone());
        messages.append(nudge);
        agent
            .cells
            .events
            .emit(meka_base::ports::EngineEvent::Nudged { kind, text })
            .await;
        if let Some(said) = said {
            agent
                .cells
                .events
                .emit(meka_base::ports::EngineEvent::Notice(said))
                .await;
        }
        arrivals.announce(&agent.cells.events).await;
        Ok(())
    }

    /// Take back a prompt whose turn produced nothing at all, for a caller whose prompt will be
    /// produced again ([`meka_base::conversation::PromptRetention::Withdraw`]).
    ///
    /// Whether the prompt reached disk decides how. Persisted, it is withdrawn by appending an
    /// [`meka_base::conversation::Event::Repair`] rather than deleting a row: the log stays
    /// append-only, and the materialized view (what a later turn sends) loses the orphan.
    /// Unpersisted, it has to be dropped from memory instead, because a `Repair` is
    /// position-relative and writing one for an `Append` that never reached disk would, on reload,
    /// delete whatever message does sit at the end of the stored log. A withdrawal that is
    /// announced has happened, for a host whose client has to be told whether its prompt is still
    /// there; one whose save fails is undone in memory too, so memory and the store keep the prompt
    /// alike, and is not announced. Whether the prompt was withdrawn.
    pub(super) async fn withdraw_unanswered_prompt(
        &self,
        agent: &Agent,
        session_id: Uuid,
        messages: &mut Conversation,
    ) -> bool {
        // The items rode the message that is leaving, so they are owed to the next turn. Offered
        // at once, in the same write as the withdrawal where there is one, so the two facts cannot
        // come apart; the driver that opened this turn on them decides how long to wait before it.
        let not_before = agent.store.clock().now();
        if self.user_saved {
            let withdrawal = messages.replace_tail(1, Vec::new());
            if let Err(error) = agent
                .save_event_resetting_inbox(session_id, &withdrawal, &self.inbox_ids, not_before)
                .await
            {
                messages.pop_repair();
                tracing::warn!(
                    "failed to withdraw an unanswered prompt; it stays in the conversation: {error}"
                );
                return false;
            }
        } else {
            // Reached only when a database write failed.
            messages.pop_unsaved();
            if let Err(error) = agent
                .journal
                .reset_pending(&self.inbox_ids, not_before)
                .await
            {
                tracing::warn!("failed to offer withdrawn inbox items again: {error}");
            }
        }
        agent.cells.events.emit(EngineEvent::PromptWithdrawn).await;
        true
    }
}
/// How much of the provider's rejection text is carried into the conversation. Long enough to keep
/// the specific complaint (Anthropic's runs to about 150 characters), short enough that a provider
/// echoing the request body back can't flood the window.
pub(super) const REJECTION_REASON_CHARS: usize = 600;
/// How much of a neutralized `tool_use`'s arguments are quoted in its result. They are there so
/// the model can see what it sent, which a short prefix answers; carrying them whole would re-send
/// the very bytes the provider may have objected to.
pub(super) const QUOTED_ARGUMENTS_CHARS: usize = 400;
/// Rewrite `messages` so nothing the provider can reject on content grounds survives, to the depth
/// `tier` allows, replacing what it removes with a note carrying `reason`. Returns `None` when this
/// tier found nothing to rewrite, which the caller reads as "try the next tier, and if there isn't
/// one this rejection isn't about content".
///
/// The tiers differ in how much of the turn's own content they destroy, not in what they are
/// willing to break: **neither changes the shape of the conversation**, and every `tool_use` /
/// `tool_result` pair survives both of them intact. `Attachments` removes only non-text blocks,
/// which leaves a text-only tool result and a call's arguments untouched; `ToolExchanges` exists
/// because those can be rejected too.
///
/// Neither tier ever touches a message's plain text outside a tool exchange. That is the user's own
/// prompt, and a turn that answers a rejection by deleting what the user typed is not a recovery.
pub(super) fn degrade_rejected_content(
    messages: &[Message],
    reason: &str,
    tier: DegradeTier,
    refuser: Refuser,
) -> Option<Vec<Message>> {
    let reason = meka_base::text::cut_chars(
        &meka_base::conversation::scrub_for_harness_note(reason),
        REJECTION_REASON_CHARS,
    );
    match tier {
        DegradeTier::Attachments => strip_non_text_content(messages, &reason, refuser),
        DegradeTier::ToolExchanges => {
            // Declines unless there is an exchange to empty, which is the only thing this tier
            // adds. Falling back to what the tier before it does would re-send the body that tier
            // just had rejected, spending the turn's last attempt to change nothing.
            let emptied = neutralize_tool_exchanges(messages, &reason, refuser)?;
            // And having fired, it subsumes: a turn only reaches here by having `Attachments`
            // undone, so anything that tier had removed is back in `messages` and must go again.
            // Second, over the emptied messages, since a tool result whose content this tier has
            // already replaced has nothing left to strip.
            Some(strip_non_text_content(&emptied, &reason, refuser).unwrap_or(emptied))
        }
    }
}
/// Whether a tool result's item is an attachment the first tier takes out: an image, or a tool
/// reference the endpoint expands into a schema. The tool's words and Meka's own items (a note, a
/// caption, a large output's reference) are text, and stay.
fn is_attachment(item: &ToolResultContent) -> bool {
    matches!(
        item,
        ToolResultContent::Image { .. } | ToolResultContent::ToolReference { .. }
    )
}

/// [`DegradeTier::Attachments`]: replace attachments, leaving every `tool_use` and `tool_result`
/// where it is.
///
/// Structure is preserved rather than pruned. A `tool_use` whose result is dropped would be an
/// orphan the provider rejects in a *new* way, and dropping the `tool_use` itself is worse still:
/// the tool has already run, side effects and all, so erasing the record invites the model to run
/// it again. Instead the `tool_result` keeps its `tool_use_id`, its words and the outcome its call
/// reported, with a note in place of what was taken, so the model needs no new concept to
/// understand it and no host needs new rendering. A tool reference taken this way is a load the
/// view no longer shows, which [`meka_tools::load_tool::loaded_tool_names`] reads by the item
/// that is gone, the result still standing as a success.
pub(super) fn strip_non_text_content(
    messages: &[Message],
    reason: &str,
    refuser: Refuser,
) -> Option<Vec<Message>> {
    let (result_refused, image_refused) = match refuser {
        Refuser::Provider => (
            "The provider rejected this tool result",
            "the provider rejected it",
        ),
        Refuser::Meka => (
            "Meka refused to send the request carrying this tool result",
            "Meka refused to send the request carrying it",
        ),
    };
    let mut changed = false;
    let degraded: Vec<Message> = messages
        .iter()
        .map(|message| {
            let content = message
                .content
                .iter()
                .map(|block| match block {
                    ContentBlock::ToolResult {
                        tool_use_id,
                        content,
                        is_error,
                        display,
                    } if content.iter().any(is_attachment) => {
                        changed = true;
                        let mut kept: Vec<ToolResultContent> = content
                            .iter()
                            .filter(|item| !is_attachment(item))
                            .cloned()
                            .collect();
                        kept.push(ToolResultContent::HarnessNote {
                            note: format!(
                                "{result_refused}, so its non-text content was removed to keep \
                                 the conversation usable: {reason}. Do not repeat this call \
                                 unchanged."
                            ),
                        });
                        ContentBlock::ToolResult {
                            tool_use_id: tool_use_id.clone(),
                            content: kept,
                            // Whatever the call actually reported: `file_read` returned the image
                            // it was asked for and the provider rejected the request carrying it,
                            // so flagging the call as failed would teach the model the wrong
                            // lesson; the note above carries the real instruction. Carried rather
                            // than hardcoded to `false` because a tool can fail and return
                            // non-text (`mcp::handler` passes `isError: true` through beside image
                            // blocks), and a constant would rewrite an earlier turn's genuinely
                            // failed result as a success. Tier 2 sets it unconditionally: there
                            // the call and its result are both gone.
                            is_error: *is_error,
                            // What a screen draws of the call stands, as its outcome does.
                            display: display.clone(),
                        }
                    }
                    ContentBlock::Image { .. } => {
                        changed = true;
                        ContentBlock::HarnessNote {
                            note: format!(
                                "An image attached to this message was removed because \
                                 {image_refused}: {reason}."
                            ),
                        }
                    }
                    other => other.clone(),
                })
                .collect();
            Message {
                role: message.role,
                content,
                provider_fields: message.provider_fields.clone(),
            }
        })
        .collect();

    changed.then_some(degraded)
}
/// [`DegradeTier::ToolExchanges`]: empty the tool exchanges in `messages` where they stand, moving
/// what the call carried into the result that reports it.
///
/// Nothing here changes the shape of the conversation: a `tool_use` stays a `tool_use` and a
/// `tool_result` stays a `tool_result`, so the one invariant both APIs enforce on replay (that the
/// two are matched) cannot be broken by the repair. Replacing the pair with plain text would orphan
/// any `tool_result` whose call sits in already-accepted history, and every provider rejects an
/// orphan outright.
///
/// Two more things fall out of the same choice. The turn still ends in a `tool_use`, so the
/// reasoning the provider issued for it stays valid and is left alone. And the result keeps
/// `is_error` with a text body, which is byte-identical in shape to any ordinary tool failure, so
/// the model needs no new concept and no host needs new rendering.
///
/// The arguments move into the result rather than staying on the call: size is the way a `tool_use`
/// earns a rejection, so leaving it in place would leave the tier unable to reach the thing that
/// may have caused the failure. They are quoted, truncated, in the result, which is where the model
/// already looks to find out what happened to a call.
pub(super) fn neutralize_tool_exchanges(
    messages: &[Message],
    reason: &str,
    refuser: Refuser,
) -> Option<Vec<Message>> {
    let (refused, said) = match refuser {
        Refuser::Provider => (
            "The provider rejected the request carrying this call",
            "The provider said",
        ),
        Refuser::Meka => (
            "Meka refused to send the request carrying this call",
            "The refusal",
        ),
    };
    // Quoted here rather than looked up per result, because a result reports a call that appears
    // earlier in the window and the rewrite below visits blocks in order.
    //
    // A result whose call is *outside* the window has no entry, and gets a note without the
    // arguments. The reverse cannot happen: a call precedes its result, so a call inside the
    // window always has its result inside it too.
    let quoted_arguments: HashMap<&str, String> = messages
        .iter()
        .flat_map(|message| message.content.iter())
        .filter_map(|block| match block {
            ContentBlock::ToolUse {
                id,
                name,
                input,
                unparsed,
                ..
            } => Some((
                id.as_str(),
                format!(
                    "`{}` with {}",
                    name,
                    meka_base::text::cut_chars(
                        &meka_base::conversation::call_arguments_text(input, unparsed.as_ref()),
                        QUOTED_ARGUMENTS_CHARS
                    )
                ),
            )),
            _ => None,
        })
        .collect();

    let mut changed = false;
    let degraded: Vec<Message> = messages
        .iter()
        .map(|message| {
            let content = message
                .content
                .iter()
                .map(|block| match block {
                    ContentBlock::ToolUse { id, name, .. } => {
                        changed = true;
                        // `{}` for the arguments, and none of what the model sent: the result
                        // below says what was taken and quotes the call.
                        ContentBlock::ToolUse {
                            id: id.clone(),
                            name: name.clone(),
                            input: serde_json::json!({}),
                            unparsed: None,
                            provider_fields: None,
                        }
                    }
                    ContentBlock::ToolResult { tool_use_id, .. } => {
                        changed = true;
                        let call = match quoted_arguments.get(tool_use_id.as_str()) {
                            Some(quoted) => format!(" The call was {quoted}."),
                            None => String::new(),
                        };
                        ContentBlock::ToolResult {
                            tool_use_id: tool_use_id.clone(),
                            content: vec![ToolResultContent::HarnessNote {
                                note: format!(
                                    "{refused}, so its arguments and result were removed to keep \
                                     the conversation usable.{call} {said}: {reason}. Do not \
                                     repeat this call unchanged."
                                ),
                            }],
                            is_error: true,
                            display: None,
                        }
                    }
                    other => other.clone(),
                })
                .collect();
            Message {
                role: message.role,
                content,
                provider_fields: message.provider_fields.clone(),
            }
        })
        .collect();

    changed.then_some(degraded)
}
/// Whether a failed provider call is one the turn may answer by degrading its own content.
///
/// Three rules. [`MekaError::InvalidRequest`] qualifies: the classifier produces it only for a
/// completion, and it means "degrade what this turn appended". [`MekaError::RequestTooLarge`]
/// qualifies for the same reason: the older images are gone, so the newest content is what is
/// left to degrade. [`MekaError::RetryableProvider`]
/// qualifies only as a 5xx answering a completion (`server_error_on_completion`), reached once the
/// retries are spent, because that is how a deterministic gateway error bricks a session; a
/// dropped connection, a 429 or a token endpoint's 5xx say nothing about the content, and a
/// degraded retry that succeeds because an outage ended is persisted as proven-good by
/// `TurnRecovery::persist_vindicated_repair`, so guessing wrong there deletes a file the model had
/// read. And `content_started` excludes both: a retry with degraded content would re-emit what the
/// user has already seen, whichever variant carried the news.
/// `a_five_hundred_outliving_its_retries_degrades_rather_than_stranding_the_session` and
/// `run_turn_does_not_retry_a_rejection_with_nothing_to_degrade` pin the rules.
pub(super) fn rejection_may_blame_content(error: &MekaError, content_started: bool) -> bool {
    if content_started {
        return false;
    }
    match error {
        MekaError::RetryableProvider {
            server_error_on_completion,
            ..
        } => *server_error_on_completion,
        error => Refuser::of(error).is_some(),
    }
}
impl Agent {
    /// A rejection for length, as the output cap's where the profile states one that explains it:
    /// the request is under the compaction ceiling, so by the session's own settings it is not too
    /// long, but beside the cap it runs past the context window, which an endpoint that holds the
    /// cap back from the window refuses. Compacting is no remedy then, so the turn is not
    /// compacted for it. Every other error comes back as it was. Both provider calls, a streamed
    /// round and a completion, end their failures here with the messages they sent.
    ///
    /// The cap and the window are those of the profile the request was sent on, a fallback's
    /// included, as its provider was built with them. The request is sized by the larger of the
    /// last measurement and an estimate of `sent`: the measurement predates what the request added
    /// since (a prompt, tool results), and a session opened from an archive has no measurement at
    /// all.
    pub(super) fn attribute_overflow(&self, error: MekaError, sent: &[Message]) -> MekaError {
        let MekaError::ContextOverflow(message) = error else {
            return error;
        };
        let serving = self.cells.profile.current();
        let profile = serving.profile;
        let window = serving.context_window;
        let cap = serving.max_output_tokens;
        let size = self
            .cells
            .context_occupancy()
            .max(self.cells.estimate_context_tokens(sent));
        let ceiling =
            meka_tools::session::context_ceiling(window, self.options.context_ceiling_percent);
        match cap {
            Some(cap) if window > 0 && size <= ceiling && size.saturating_add(cap) > window => {
                MekaError::OutputCapTooLarge {
                    profile,
                    conversation_tokens: size,
                    max_output_tokens: cap,
                    context_window: window,
                    message,
                }
            }
            _ => MekaError::ContextOverflow(message),
        }
    }
}

/// Whether a failed provider call should be retried, and if so, after how long. Pure and
/// sleep-free so it's unit-testable in isolation from the async retry loops in `run_streaming` and
/// `run_turn`'s non-streaming branch, which both call this with their current `retries` count
/// (0-indexed, incremented by the caller only when this returns `Some`). `content_started` must
/// always be `false` for the non-streaming path: nothing is ever partially visible there, so every
/// retryable failure is retryable regardless of prior attempts within the same call.
///
/// `elapsed` is measured from the first attempt, and refuses a further one once the sequence has
/// been running for [`meka_provider::retry::RETRY_BUDGET`]. That limits cost in a way the attempt
/// cap alone does not: an attempt that fails by running out the idle timeout costs 300 seconds, and
/// three of those is fifteen minutes of waiting on a turn that fails anyway, plus up to three
/// completions the provider may have generated and billed. It bounds where the next attempt may
/// begin rather than where the sequence ends, since the attempt that spends the budget still runs
/// to its own conclusion; `RETRY_BUDGET` says why a total cannot be bounded here. See also
/// `meka_base::error::provider_transport_error` for why this cannot be done by refusing to retry
/// timeouts instead.
///
/// Checked before the delay rather than after, so an exhausted budget surfaces the provider's own
/// error immediately instead of sleeping first to say the same thing later.
pub(super) fn should_retry_provider_error(
    error: &MekaError,
    content_started: bool,
    retries: u32,
    elapsed: std::time::Duration,
) -> Option<std::time::Duration> {
    if elapsed >= meka_provider::retry::RETRY_BUDGET {
        return None;
    }
    match error {
        MekaError::RetryableProvider { retry_after, .. }
            if !content_started && retries < meka_provider::retry::MAX_PROVIDER_RETRIES =>
        {
            Some(meka_provider::retry::backoff_delay(
                retries + 1,
                *retry_after,
            ))
        }
        // A mid-stream transport failure (SSE decode error, dropped connection, idle timeout) is
        // transient: retry it with backoff, but only before any output was told through `Events`,
        // so a retry can't double-emit. Mirrors codex's `retry_transport` behavior.
        MekaError::StreamError(_)
            if !content_started && retries < meka_provider::retry::MAX_PROVIDER_RETRIES =>
        {
            Some(meka_provider::retry::backoff_delay(retries + 1, None))
        }
        _ => None,
    }
}
#[cfg(test)]
mod tests;
