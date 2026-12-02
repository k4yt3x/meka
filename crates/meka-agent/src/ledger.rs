//! A turn's ledger: what a turn has done that its ending must account for, kept outside the
//! turn's task. The engine writes it as the turn goes and settles every ending it reaches from it;
//! a turn whose task was aborted, dropped or panicked is settled from the same record by
//! [`Agent::settle_dead_turn`], since what the turn spent, the outcomes it held and the fate of
//! its prompt otherwise die with the task.

use std::sync::Arc;

use meka_base::{
    conversation::{Conversation, Message, PromptRetention, StopReason},
    error::MekaError,
    permission::Permission,
    stats::TokenUsage,
    task::BackgroundTask,
    turn::{CancelReason, TurnEnding, TurnSource},
};
use uuid::Uuid;

use crate::Agent;

/// The record of one turn, written by the engine as the turn goes. A handle: its clones share one
/// record, so a caller that hands one in through [`crate::TurnInput::ledger`] reads what the turn
/// wrote however its task ended. One per turn: the turn's start clears what an earlier one wrote.
#[derive(Clone, Default)]
pub struct TurnLedger(Arc<std::sync::Mutex<Entries>>);

#[derive(Default)]
struct Entries {
    turn_id: Option<Uuid>,
    session_id: Option<Uuid>,
    /// Who opened the turn and at what level, as its row records them.
    opening: Option<(TurnSource, Permission)>,
    row: Row,
    /// What the turn's accepted requests reported spending.
    rounds: TokenUsage,
    /// What the compactions the turn ran spent.
    compactions: TokenUsage,
    /// Outcomes the turn holds that no saved message carries yet. The hold is this record and
    /// nothing in the store: the save of the message that carries an outcome delivers it, and one
    /// the turn ends without saving is let go, ready as it was.
    claimed: Vec<BackgroundTask>,
    prompt: Option<LedgerPrompt>,
    /// The fallback that served the turn, when one did, for the row of a turn that died: written
    /// where the turn's scope ends, which puts the named profile back.
    fallback: Option<String>,
    /// A request of the turn was accepted, from the moment the engine goes to mark the inbox
    /// delivered on it: from then on the turn may have appended after its prompt.
    accepted: bool,
    /// How the turn ends, decided and counted before the first write that records it.
    closing: Option<Closing>,
    prompt_withdrawn: bool,
    /// The engine reached its own end of the turn: there is nothing left to settle.
    settled: bool,
}

/// Where the turn's row stands.
#[derive(Default, Clone, Copy, PartialEq, Eq, Debug)]
enum Row {
    #[default]
    Unopened,
    /// Its write is under way: the store may have it or not, and closing it is right either way,
    /// since an update of a row that never landed matches nothing.
    Opening,
    Open,
    /// The store refused the row; the turn ran without one, and nothing closes it.
    Unrecorded,
    Closed,
}

/// The turn's prompt, as settling it needs it: the message the turn opened with, the outcomes and
/// items it carries, what becomes of it if the turn produces nothing, and whether it is on disk.
#[derive(Clone)]
pub(crate) struct LedgerPrompt {
    pub(crate) message: Message,
    /// The ids of the outcomes the message carries that no save has delivered yet: its save
    /// delivers them.
    pub(crate) outcomes: Vec<String>,
    pub(crate) inbox_ids: Vec<Uuid>,
    /// Items a join is writing onto the prompt, from just before its write until the engine sees
    /// it return: the stored prompt carries them once the store has taken the write, which a task
    /// that died inside it leaves unknown, so a withdrawal of the stored prompt offers them again
    /// as well.
    joining: Vec<Uuid>,
    /// What becomes of the prompt once that join is on disk, for as long as it is being written:
    /// a join that carries an outcome's report makes the prompt one to keep, since the write
    /// that joins the report delivers the outcome, and a task that died inside it leaves unknown
    /// whether the store took it.
    joining_retention: Option<PromptRetention>,
    pub(crate) retention: PromptRetention,
    /// Whether the engine has seen the prompt's save return: written an await after the save, so
    /// a task that died inside it leaves the store ahead of this.
    pub(crate) saved: bool,
    /// How many messages the view held once the prompt was appended. The stored view holds at
    /// least as many once the prompt is on disk; a join or a cut reply taken back leaves the count
    /// as it was.
    view_len: usize,
    /// A compaction has rewritten the log since the prompt, so a kept copy of it at the end of the
    /// stored log is not a prompt nothing answered.
    rewritten: bool,
}

/// How a turn ends, as the ending is recorded: decided once, with the counters taken then, so
/// that writing it again, after a task that died while it was being written, counts nothing twice.
#[derive(Clone)]
struct Closing {
    ending: TurnEnding,
    /// What the turn spent, its rounds' and its compactions'.
    spent: TokenUsage,
    /// Whether the session's counters go to its row with it.
    saves_stats: bool,
}

/// What [`Agent::settle_dead_turn`] recorded of a turn its task did not see to the end.
pub struct TurnSettlement {
    #[allow(
        dead_code,
        reason = "only this crate's tests read which turn was settled"
    )]
    pub(crate) turn_id: Uuid,
    /// How the turn ended, as its row now records it.
    pub ending: TurnEnding,
    #[allow(
        dead_code,
        reason = "only this crate's tests read it; the ledger answers it for every ending"
    )]
    pub(crate) prompt_withdrawn: bool,
}

impl TurnLedger {
    fn entries(&self) -> std::sync::MutexGuard<'_, Entries> {
        meka_base::sync::lock(&self.0)
    }

    /// The turn `turn_id` begins, holding `claimed` for its prompt to carry.
    pub(crate) fn begin(&self, turn_id: Uuid, claimed: Vec<BackgroundTask>) {
        *self.entries() = Entries {
            turn_id: Some(turn_id),
            claimed,
            ..Entries::default()
        };
    }

    /// The turn's row is about to be written, in `session_id` by `source` at `permission`.
    pub(crate) fn opening_the_row(
        &self,
        session_id: Uuid,
        source: TurnSource,
        permission: Permission,
    ) {
        let mut entries = self.entries();
        entries.session_id = Some(session_id);
        entries.opening = Some((source, permission));
        entries.row = Row::Opening;
    }

    /// The turn's row was written, or `recorded` says the store refused it.
    pub(crate) fn row_written(&self, recorded: bool) {
        self.entries().row = if recorded { Row::Open } else { Row::Unrecorded };
    }

    /// A request of the turn was accepted: written before the engine marks the inbox delivered
    /// on it.
    pub(crate) fn request_accepted(&self) {
        self.entries().accepted = true;
    }

    pub(crate) fn add_rounds(&self, usage: &TokenUsage) {
        self.entries().rounds.add(usage);
    }

    pub(crate) fn add_compaction(&self, usage: &TokenUsage) {
        self.entries().compactions.add(usage);
    }

    /// The turn holds `outcomes`, once each: whoever read them for the turn may say so too.
    pub fn claim(&self, outcomes: &[BackgroundTask]) {
        let mut entries = self.entries();
        for outcome in outcomes {
            if !entries.claimed.iter().any(|held| held.id == outcome.id) {
                entries.claimed.push(outcome.clone());
            }
        }
    }

    /// `outcomes` are no longer the turn's: a saved message carries them, which delivered them, or
    /// no message of the turn will, and they are ready for a later read.
    pub(crate) fn unclaim(&self, outcomes: &[BackgroundTask]) {
        let mut entries = self.entries();
        // Only what the turn holds is the turn's to let go of: an outcome carried that never
        // reached the ledger fails here, under every test whose round carries an outcome, rather
        // than in a turn that reads it a second time.
        debug_assert!(
            outcomes
                .iter()
                .all(|outcome| entries.claimed.iter().any(|held| held.id == outcome.id)),
            "the turn holds every outcome it lets go of"
        );
        entries
            .claimed
            .retain(|held| !outcomes.iter().any(|outcome| outcome.id == held.id));
    }

    /// The outcomes the turn holds for a message it has not seen saved.
    pub fn claimed(&self) -> Vec<BackgroundTask> {
        self.entries().claimed.clone()
    }

    /// The turn appended its prompt, carrying `outcomes` of those it holds, which made the view
    /// `view_len` messages long.
    pub(crate) fn open_prompt(
        &self,
        message: Message,
        outcomes: &[BackgroundTask],
        inbox_ids: Vec<Uuid>,
        retention: PromptRetention,
        view_len: usize,
    ) {
        self.entries().prompt = Some(LedgerPrompt {
            message,
            outcomes: outcomes.iter().map(|outcome| outcome.id.clone()).collect(),
            inbox_ids,
            joining: Vec::new(),
            joining_retention: None,
            retention,
            saved: false,
            view_len,
            rewritten: false,
        });
    }

    /// The prompt the turn appended left memory unsaved, to be built again: the turn holds none
    /// until it appends one.
    pub(crate) fn forget_prompt(&self) {
        self.entries().prompt = None;
    }

    /// The prompt is on disk, and with it the outcomes it carries.
    pub(crate) fn prompt_saved(&self) {
        let mut entries = self.entries();
        let Some(prompt) = entries.prompt.as_mut() else {
            return;
        };
        prompt.saved = true;
        let carried = std::mem::take(&mut prompt.outcomes);
        entries.claimed.retain(|held| !carried.contains(&held.id));
    }

    /// Items an interrupt brought are about to join the prompt, in a write that stamps
    /// `inbox_ids` and makes the prompt one to deal with as `retention` says.
    pub(crate) fn prompt_joining(&self, inbox_ids: Vec<Uuid>, retention: PromptRetention) {
        if let Some(prompt) = self.entries().prompt.as_mut() {
            prompt.joining = inbox_ids;
            prompt.joining_retention = Some(retention);
        }
    }

    /// The write of a join was refused with nothing written: nothing is joining the prompt.
    pub(crate) fn prompt_not_joined(&self) {
        if let Some(prompt) = self.entries().prompt.as_mut() {
            prompt.joining.clear();
            prompt.joining_retention = None;
        }
    }

    /// Items an interrupt brought joined the prompt, saved with it: the prompt now reads
    /// `message` and carries `inbox_ids` besides its own. `retention` is what becomes of it now,
    /// whichever message they joined.
    pub(crate) fn prompt_joined(
        &self,
        joined: Option<(Message, Vec<Uuid>)>,
        retention: PromptRetention,
    ) {
        if let Some(prompt) = self.entries().prompt.as_mut() {
            if let Some((message, inbox_ids)) = joined {
                prompt.message = message;
                prompt.inbox_ids.extend(inbox_ids);
                prompt.joining.clear();
                prompt.joining_retention = None;
            }
            prompt.retention = retention;
        }
    }

    /// A compaction rewrote the log. One after the prompt carried it to disk, in the kept tail or
    /// inside the boundary's summary, whatever became of its own save; one before the prompt
    /// rewrote nothing the prompt stands on.
    pub(crate) fn log_rewritten(&self) {
        let rewrote_the_prompt = match self.entries().prompt.as_mut() {
            Some(prompt) => {
                prompt.rewritten = true;
                true
            }
            None => false,
        };
        if rewrote_the_prompt {
            self.prompt_saved();
        }
    }

    pub(crate) fn prompt(&self) -> Option<LedgerPrompt> {
        self.entries().prompt.clone()
    }

    pub(crate) fn prompt_withdrawn(&self) {
        self.entries().prompt_withdrawn = true;
    }

    /// The fallback that served the turn to its end, or none when the session's own profile did.
    pub(crate) fn serving(&self, fallback: Option<String>) {
        self.entries().fallback = fallback;
    }

    /// The engine has reached its own end of the turn, however it ended.
    pub(crate) fn mark_settled(&self) {
        self.entries().settled = true;
    }

    /// How the turn ended, once the engine decided it.
    pub fn ending(&self) -> Option<TurnEnding> {
        self.entries()
            .closing
            .as_ref()
            .map(|closing| closing.ending.clone())
    }

    /// Whether the turn took its prompt back.
    pub fn took_its_prompt_back(&self) -> bool {
        self.entries().prompt_withdrawn
    }

    /// Who opened the turn and at what level, from the moment its row is about to be written.
    pub fn opening(&self) -> Option<(TurnSource, Permission)> {
        self.entries().opening
    }
}

impl Agent {
    /// The ledger of the turn this agent is running, a compaction run as its own turn included.
    pub(crate) fn turn_ledger(&self) -> Option<TurnLedger> {
        meka_base::sync::lock(&self.ledger).clone()
    }

    /// Write the running turn's ledger, when a turn is running.
    pub(crate) fn in_ledger(&self, write: impl FnOnce(&TurnLedger)) {
        if let Some(ledger) = self.turn_ledger() {
            write(&ledger);
        }
    }

    /// Close the turn `ledger` describes as `ended`, the one door every turn's ending goes
    /// through: the counters, the row with what the turn spent and the profile that served it,
    /// and the ending in the ledger. A completed turn counts as one; one that failed or was
    /// canceled still spent what its finished rounds reported, which is kept the way compaction's
    /// is, without counting a turn, and a compaction run between turns counts none. A worker shares
    /// its root's counters, so its turns are the root's spend and not the root's turns, and only
    /// the root writes them to its row, where the parent-inclusive totals belong. A turn whose
    /// opening found nothing left to open on ([`MekaError::EmptyPrompt`]) failed at nothing: its
    /// driver closes it as a turn somebody stopped, and the row says the same. Answers the ending
    /// and the turn's whole spend, its rounds' and its compactions'.
    ///
    /// The ending is decided, and the counters taken, before the first write: a ledger that holds
    /// an ending already, from a close a dead task never finished, has that same ending written
    /// again, `ended` aside, and nothing counted twice.
    pub(crate) async fn close_from_ledger(
        &self,
        ledger: &TurnLedger,
        ended: std::result::Result<StopReason, &MekaError>,
        reason: Option<CancelReason>,
        served_by: Option<String>,
    ) -> (TurnEnding, TokenUsage) {
        let (closing, turn_id, session_id, row) = {
            let mut entries = ledger.entries();
            let closing = match entries.closing.clone() {
                Some(closing) => closing,
                None => {
                    let closing = self.decide_the_ending(&entries, ended, reason, served_by);
                    entries.closing = Some(closing.clone());
                    closing
                }
            };
            (closing, entries.turn_id, entries.session_id, entries.row)
        };
        // Persisted onto the session row so `/status` survives a resume. Best-effort: a store
        // hiccup must not fail the turn.
        if closing.saves_stats
            && let Some(session_id) = session_id
            && let Err(error) = self
                .store
                .save_session_stats(session_id, &self.session_stats.snapshot())
                .await
        {
            tracing::warn!("failed to persist session stats: {error}");
        }
        // Closed for a sub-agent's turn as well: the counter write skips a sub-agent to keep the
        // parent's totals off the child, and a turn is the child's own.
        if matches!(row, Row::Opening | Row::Open)
            && let Some(turn_id) = turn_id
            && let Err(error) = self.journal.close_turn(turn_id, &closing.ending).await
        {
            tracing::warn!("failed to record the turn's ending: {error}");
        }
        {
            let mut entries = ledger.entries();
            if matches!(entries.row, Row::Opening | Row::Open) {
                entries.row = Row::Closed;
            }
        }
        (closing.ending, closing.spent)
    }

    /// The ending of the turn `entries` describe, ended as `ended`, with the session's counters
    /// taken for it: what [`Self::close_from_ledger`] decides once.
    fn decide_the_ending(
        &self,
        entries: &Entries,
        ended: std::result::Result<StopReason, &MekaError>,
        reason: Option<CancelReason>,
        served_by: Option<String>,
    ) -> Closing {
        let rounds = &entries.rounds;
        // A compaction run between turns is work Meka did on its own, not a turn anybody asked for.
        let completes_a_turn =
            ended.is_ok() && !matches!(entries.opening, Some((TurnSource::Compaction, _)));
        if completes_a_turn && self.role.is_root() {
            self.session_stats.record_turn(rounds);
        } else {
            self.session_stats.record_untracked_tokens(rounds);
        }
        let mut spent = entries.compactions.clone();
        spent.add(rounds);
        let usage = meka_base::turn::TurnUsage::from(&spent);
        let ending = match ended {
            Ok(stop_reason) => TurnEnding::succeeded(stop_reason, usage),
            // Every stop goes through the signal and names itself; a bare one, which nothing
            // fires, reads as asked for.
            Err(MekaError::Interrupted) => {
                TurnEnding::canceled(usage, reason.unwrap_or(CancelReason::Client))
            }
            Err(MekaError::EmptyPrompt) => TurnEnding::canceled(usage, CancelReason::Client),
            Err(error) => TurnEnding::failed(error, usage),
        }
        .served_by(served_by);
        Closing {
            saves_stats: (completes_a_turn || !spent.is_empty()) && self.role.is_root(),
            ending,
            spent,
        }
    }

    /// Settle a turn whose task ended before the turn did, from what `ledger` recorded of it:
    /// the row closed as `failure` with what the turn had spent, as stopped for `stopped_for`
    /// where its task was ended for not heeding that stop, or with the ending a close the task
    /// never finished had decided; the counters written; the prompt dealt with as
    /// [`Self::settle_dead_prompt`] says; the outcomes the turn still held let go; and the turn's
    /// request for a compaction dropped. `None`, and nothing written, for a turn the engine saw
    /// to its own end, and for one that never began writing its row, which nothing announced; the
    /// outcomes the latter held are let go all the same, a turn whose future was dropped before
    /// it was first polled included.
    ///
    /// Called only once the turn's task has ended: aborted and awaited, or panicked. The end of
    /// the task is what clears the turn's scope and records the profile that served it; a task
    /// still unwinding would clear the scope of whichever turn runs by then.
    ///
    /// An outcome the turn held is delivered exactly when a message of the turn that carries it
    /// reached the store, whichever side of that write the task died on: the stamp is made in the
    /// write's transaction, and holding an outcome writes nothing.
    ///
    /// The conversation died with the task. Before the session runs another turn its caller reads
    /// it again and resets what this agent keeps against it, with these two calls in this order:
    /// [`meka_store::Store::load_conversation`] for the session, then
    /// [`Agent::reset_conversation_markers`] on what it answered.
    pub async fn settle_dead_turn(
        &self,
        ledger: &TurnLedger,
        failure: &MekaError,
        stopped_for: Option<CancelReason>,
    ) -> Option<TurnSettlement> {
        let (turn_id, session_id, row, settled, fallback) = {
            let entries = ledger.entries();
            (
                entries.turn_id,
                entries.session_id,
                entries.row,
                entries.settled,
                entries.fallback.clone(),
            )
        };
        if settled {
            return None;
        }
        let ending = match row {
            Row::Opening | Row::Open | Row::Unrecorded => {
                let ended = match stopped_for {
                    Some(_) => &MekaError::Interrupted,
                    None => failure,
                };
                Some(
                    self.close_from_ledger(ledger, Err(ended), stopped_for, fallback)
                        .await
                        .0,
                )
            }
            Row::Closed => ledger.ending(),
            Row::Unopened => None,
        };
        let prompt_withdrawn = match (session_id, turn_id) {
            (Some(session_id), Some(turn_id)) => {
                self.settle_dead_prompt(session_id, turn_id, ledger).await
            }
            _ => false,
        };
        // What the turn held for a message no save took is ready still: nothing was written for
        // the hold, which is let go with the turn.
        ledger.unclaim(&ledger.claimed());
        // The turn's own request for a compaction, which no turn after it may act on.
        drop(meka_base::sync::lock(&self.cells.pending_compaction).take());
        ledger.mark_settled();
        ending.zip(turn_id).map(|(ending, turn_id)| TurnSettlement {
            turn_id,
            ending,
            prompt_withdrawn,
        })
    }

    /// Deal with a dead turn's prompt, judged on the log as stored, which is all that is left of
    /// the turn and what the next one runs on; whether it was taken back. Taking a prompt back is
    /// the one thing here that destroys something, so a dead turn does it only when nothing can
    /// be lost by it.
    ///
    /// A prompt a compaction rewrote is on disk in the kept tail or the summary, and is neither
    /// taken back nor saved again. Otherwise the stored view is read once, and the prompt is on
    /// disk when it holds at least as many messages as the view did once the prompt was appended,
    /// whatever the ledger's own flag says, since that is written an await after the save; the
    /// flag answers only when the read fails, and a read that fails takes nothing back. Not on
    /// disk, a prompt to be withdrawn has only its items to offer again, and a kept one is saved,
    /// as a stopped turn's is, which delivers the outcomes it carries; one that cannot be leaves
    /// them held, for the caller to let go. On disk, the outcomes it carries were delivered by
    /// the write that put it there, and a prompt to be
    /// withdrawn is taken back, its items and those a join was writing onto it offered again, only
    /// when no request of the turn was accepted and the stored log still ends on a turn's opening
    /// ([`Conversation::ends_on_a_turn_opening`], which the stopped turn asks of the log in
    /// memory); otherwise it stays, answered or not, and a kept one stays too. A prompt a join
    /// was being written onto is dealt with as that join leaves it: the store may have taken the
    /// write, and a report the join carried is then in the stored prompt and nowhere else, its
    /// outcome delivered.
    ///
    /// Stricter than a stopped turn's rule in one case, on purpose: a reply accepted, cut, and
    /// kept none of. A stopped turn takes its prompt back then, since it counts the log's rows and
    /// knows that nothing follows the prompt; a dead one keeps it, because that count died with
    /// its task, and the stored log alone cannot tell the prompt from a nudge that followed an
    /// accepted request. Kept, the prompt's items stay delivered and in the conversation, for the
    /// next turn to answer. With no request accepted, the prompt is the last message that opens a
    /// turn in the log: what the turn appends after its prompt it appends only once a request was
    /// accepted.
    async fn settle_dead_prompt(
        &self,
        session_id: Uuid,
        turn_id: Uuid,
        ledger: &TurnLedger,
    ) -> bool {
        let Some(prompt) = ledger.prompt() else {
            return false;
        };
        if prompt.rewritten {
            return false;
        }
        let stored = match self.store.load_view_events(session_id).await {
            Ok(events) => Some(Conversation::from_events(events)),
            Err(error) => {
                tracing::warn!(
                    "failed to read the log of a dead turn's session; its prompt is judged by \
                     whether the engine saw it saved: {error}"
                );
                None
            }
        };
        let on_disk = stored
            .as_ref()
            .map_or(prompt.saved, |stored| stored.len() >= prompt.view_len);
        let not_before = self.store.clock().now();
        if !on_disk {
            return match prompt.retention {
                PromptRetention::Withdraw => {
                    if let Err(error) = self
                        .journal
                        .reset_pending(&prompt.inbox_ids, not_before)
                        .await
                    {
                        tracing::warn!("failed to offer withdrawn inbox items again: {error}");
                    }
                    ledger.prompt_withdrawn();
                    true
                }
                PromptRetention::Keep => {
                    match self
                        .save_prompt_as_it_stands(
                            session_id,
                            &prompt.message,
                            &prompt.inbox_ids,
                            &prompt.outcomes,
                            Some(turn_id),
                        )
                        .await
                    {
                        Ok(()) => ledger.prompt_saved(),
                        Err(error) => {
                            tracing::warn!("failed to save a dead turn's prompt: {error}");
                        }
                    }
                    false
                }
            };
        }
        ledger.prompt_saved();
        let accepted = ledger.entries().accepted;
        let Some(mut stored) = stored else {
            return false;
        };
        let retention = prompt.joining_retention.unwrap_or(prompt.retention);
        if retention == PromptRetention::Keep || accepted || !stored.ends_on_a_turn_opening() {
            return false;
        }
        let withdrawal = stored.replace_tail(1, Vec::new());
        // What a join was writing goes back with the prompt too: an item the store never stamped
        // is offered again as it already was.
        let offered: Vec<Uuid> = prompt
            .inbox_ids
            .iter()
            .chain(&prompt.joining)
            .copied()
            .collect();
        match self
            .journal
            .save_event_resetting_inbox(
                session_id,
                &withdrawal,
                &offered,
                not_before,
                Some(turn_id),
            )
            .await
        {
            Ok(_) => {
                ledger.prompt_withdrawn();
                true
            }
            Err(error) => {
                tracing::warn!(
                    "failed to withdraw a dead turn's unanswered prompt; it stays in the \
                     conversation: {error}"
                );
                false
            }
        }
    }
}

#[cfg(test)]
mod tests;
