//! The edits of a session's rows that a session resident here makes on its own task and the
//! catalog makes on a dormant one, each one function both paths call: a rewind, a fork, what a
//! compaction's caller is answered, and the transcript a copy for a person is made from.

use std::{collections::HashMap, num::NonZeroUsize, path::PathBuf};

use meka_agent::{Agent, RewindCut};
use meka_base::{
    conversation::Conversation,
    error::{MekaError, Result},
};
use meka_store::{
    ForkOverrides, RecordedEvent, SessionSummary, SourceLock, Store, inbox::ChangedItem,
};
use uuid::Uuid;

use super::{
    catalog::context_messages,
    event::{Recorded, RowPosition, SessionRecord},
    history::recorded,
    process::{Claim, Claimant, session_row},
};

/// Where a rewind takes a conversation back to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RewindTo {
    /// To before this turn, as the context holds it: every later turn goes with it.
    Turn(Uuid),
    /// So many turns back from the end.
    Turns(NonZeroUsize),
}

/// What a rewind did: its row read back, and the conversation's position after it.
#[derive(Debug, Clone)]
pub struct Rewound {
    pub rewind: Recorded,
    pub position: RowPosition,
}

/// A copy of a session to make.
#[derive(Debug, Clone, Default)]
pub struct Fork {
    /// The copy holds the conversation as it stood before this turn; none, the whole of it.
    pub at_turn: Option<Uuid>,
    /// Refused as [`MekaError::Precondition`] once the source's conversation has moved past it.
    pub unless_changed: Option<RowPosition>,
    /// The copy's working directory; none, the source's.
    pub directory: Option<PathBuf>,
    /// The copy's workspace roots beyond its directory; none, the source's.
    pub roots: Option<Vec<PathBuf>>,
    /// The id of the token that made the copy, for a host that has tokens: written on the copy's
    /// row, which never takes the source's.
    pub token_id: Option<String>,
}

/// A compaction a session is asked to run between turns.
#[derive(Debug, Clone, Default)]
pub struct Compact {
    /// What the summary is to keep in mind.
    pub instructions: Option<String>,
    /// Whether the newest messages stay verbatim after the summary; none, the compaction's own
    /// choice for one a person asks for.
    pub keep_recent: Option<bool>,
    /// Refused as [`MekaError::Precondition`] once the conversation has moved past it.
    pub unless_changed: Option<RowPosition>,
}

/// What a compaction did: its boundary's row read back, and the conversation's position after it,
/// past the tail it kept.
#[derive(Debug, Clone)]
pub struct Compacted {
    pub compaction: Recorded,
    pub position: RowPosition,
}

/// A session's history as it was recorded, each message once where it was said, with what its
/// provider said of each reply, and its scratchpad entries by name: what a person's copy of the
/// conversation is made from.
#[derive(Debug, Clone)]
pub struct Transcript {
    pub history: Vec<RecordedEvent>,
    pub scratchpad_entries: HashMap<String, String>,
}

/// Session `id`'s transcript, read from its rows: what a resident session reads while it stands
/// still, and the catalog under a dormant one's lock.
pub(super) async fn transcript(store: &Store, id: Uuid) -> Result<Transcript> {
    Ok(Transcript {
        history: store.load_history(id).await?,
        scratchpad_entries: store
            .load_all_scratchpad_entries(id)
            .await?
            .into_iter()
            .collect(),
    })
}

/// Refused as [`MekaError::Precondition`] when session `id`'s conversation is no longer at
/// `unless_changed`: HTTP's `check_if_match`, with `If-Match` as a position.
pub(super) async fn precondition(
    store: &Store,
    id: Uuid,
    unless_changed: Option<RowPosition>,
) -> Result<()> {
    let Some(expected) = unless_changed else {
        return Ok(());
    };
    let position = store.last_log_row(id).await?.unwrap_or(0);
    if position == expected.0 {
        Ok(())
    } else {
        Err(MekaError::Precondition { position })
    }
}

/// Where a rewind to `to` cuts session `id`'s context: before the first message the turn said, as
/// HTTP's rewind names it, or so many turns back, as the screen's `/rewind` and `meka session
/// rewind` count.
pub(super) async fn rewind_cut(store: &Store, id: Uuid, to: RewindTo) -> Result<RewindCut> {
    let turn = match to {
        RewindTo::Turns(turns) => return Ok(RewindCut::Turns(turns.get())),
        RewindTo::Turn(turn) => turn,
    };
    let (_, messages) = context_messages(store, id).await?;
    messages
        .iter()
        .position(|message| message.turn_id == Some(turn))
        .map(|first| RewindCut::Messages(messages.len() - first))
        .ok_or(MekaError::TurnNotInContext { turn })
}

/// Rewind `conversation`, the one session `id` resident here holds, to `to`, unless it has moved
/// past `unless_changed`: in memory and in its rows alike, through the engine's one rewind of a
/// resident conversation, as HTTP's `rewind` and the screen's `/rewind` do. Matched to the store
/// first, since the cut is counted on the store's view.
pub(super) async fn rewind_held(
    agent: &Agent,
    store: &Store,
    id: Uuid,
    conversation: &mut Conversation,
    to: RewindTo,
    unless_changed: Option<RowPosition>,
) -> Result<Rewound> {
    precondition(store, id, unless_changed).await?;
    agent.match_the_store(id, conversation).await?;
    let cut = rewind_cut(store, id, to).await?;
    if agent
        .rewind_resident(id, conversation, cut)
        .await?
        .is_none()
    {
        return Err(cut_nothing(to, conversation));
    }
    rewound(store, id).await
}

/// [`rewind_held`] on the rows of a session nothing holds in memory, whose lock the caller holds:
/// the catalog's rewind of a dormant session. Answers too each inbox item it offers again.
pub(super) async fn rewind_rows(
    store: &Store,
    id: Uuid,
    to: RewindTo,
    unless_changed: Option<RowPosition>,
) -> Result<(Rewound, Vec<ChangedItem>)> {
    precondition(store, id, unless_changed).await?;
    let cut = rewind_cut(store, id, to).await?;
    let offered = cut_rows(store, id, to, cut).await?;
    Ok((rewound(store, id).await?, offered))
}

/// Cut session `id`'s rows at `cut`, a rewind to `to`, refused as that rewind is when the
/// conversation holds nothing there. Answers each inbox item the cut offers again.
async fn cut_rows(
    store: &Store,
    id: Uuid,
    to: RewindTo,
    cut: RewindCut,
) -> Result<Vec<ChangedItem>> {
    let mut conversation = Conversation::from_events(store.load_events(id).await?);
    let rewind = match cut {
        RewindCut::Turns(turns) => conversation.rewind(turns),
        RewindCut::Messages(count) => conversation.rewind_messages(count),
    };
    let Some(rewind) = rewind else {
        return Err(cut_nothing(to, &conversation));
    };
    let (_, offered) = store.save_rewind(id, &rewind).await?;
    Ok(offered)
}

/// Why a rewind to `to` found nothing to cut in `conversation`.
fn cut_nothing(to: RewindTo, conversation: &Conversation) -> MekaError {
    match to {
        RewindTo::Turn(turn) => MekaError::TurnNotInContext { turn },
        RewindTo::Turns(_) => MekaError::TooFewTurns {
            turns: conversation.turns(),
        },
    }
}

/// The rewind just written, session `id`'s last row, as history reads it.
async fn rewound(store: &Store, id: Uuid) -> Result<Rewound> {
    let position = store.last_log_row(id).await?.unwrap_or(0);
    let entry = store.history_entry(id, position).await?.ok_or_else(|| {
        MekaError::Internal("the rewind landed but its row is not in the history".to_string())
    })?;
    Ok(Rewound {
        rewind: recorded(entry),
        position: RowPosition(position),
    })
}

/// What a fork made: the copy's row, and the claim on the copy that holds its lock, which
/// whoever continues in the copy opens it behind; none where nothing claimed it, the copy then
/// let go.
pub(super) struct Forked {
    pub(super) row: SessionSummary,
    pub(super) claim: Option<Claim>,
}

/// A fork's copy as the fork answers it: its record, and the claim [`Forked`] says.
pub(crate) struct ForkedCopy {
    pub(crate) record: SessionRecord,
    pub(crate) claim: Option<Claim>,
}

/// Copy session `id` as `fork` asks, the source held still by `source`: the precondition and the
/// turn to branch before decided on the source as it is copied, the copy made by the store's one
/// fork door, which tells its id to `claimant` ahead of its rows, cut back to before that turn,
/// and handed on under its claim, and taken back when its branch or its read fails: the copy
/// every fork makes, whichever host or command asks for it.
pub(super) async fn fork(
    store: &Store,
    id: Uuid,
    fork: Fork,
    source: SourceLock,
    claimant: Option<Claimant>,
) -> Result<Forked> {
    let Fork {
        at_turn,
        unless_changed,
        directory,
        roots,
        token_id,
    } = fork;
    let cwd = directory
        .as_deref()
        .map(meka_base::workspace::accept_cwd)
        .transpose()?;
    precondition(store, id, unless_changed).await?;
    let branch = match at_turn {
        Some(turn) => Some((turn, rewind_cut(store, id, RewindTo::Turn(turn)).await?)),
        None => None,
    };
    let overrides = ForkOverrides {
        cwd,
        additional_roots: roots,
        token_id,
    };
    // Claimed here as the store tells the id, ahead of the copy's rows: an opening or an edit of
    // the copy asked for here from the moment a listing shows it waits behind the fork.
    let mut claim = None;
    let (copy, lock) = store
        .fork_session_locked(id, overrides, source, |copy| {
            claim = claimant.and_then(|claimant| claimant.claim_copy(copy));
        })
        .await?
        .ok_or(MekaError::SessionNotFound(id))?;
    let lock = lock
        .inspect_err(|error| {
            tracing::warn!(
                "failed to lock forked session {} ahead of its row: {error}",
                copy
            );
        })
        .ok();
    // Held by the claim, which hands it to whoever continues in the copy; with no claim, let go
    // as the fork ends.
    let lock = match (&mut claim, lock) {
        (Some(claim), Some(lock)) => {
            claim.hold(lock);
            None
        }
        (_, lock) => lock,
    };
    let made = async {
        if let Some((turn, cut)) = branch {
            cut_rows(store, copy, RewindTo::Turn(turn), cut).await?;
        }
        session_row(store, copy).await
    }
    .await;
    drop(lock);
    match made {
        Ok(row) => Ok(Forked { row, claim }),
        Err(error) => {
            // Given up, never left for an opening, so the delete below can lock the copy.
            if let Some(claim) = claim {
                claim.let_go();
            }
            if let Err(error) = store.delete_session_unless_attached(copy).await {
                tracing::warn!("failed to take back fork {copy} that was not finished: {error}");
            }
            Err(error)
        }
    }
}

/// The compaction that has just landed on session `id`, its boundary as history reads it, and the
/// conversation's position past the tail it kept: what HTTP's `compact` answers.
pub(super) async fn compacted(store: &Store, id: Uuid) -> Result<Compacted> {
    let entry = match store.last_compaction(id).await? {
        Some(boundary) => store.history_entry(id, boundary).await?,
        None => None,
    }
    .ok_or_else(|| {
        MekaError::Internal("the compaction landed but its row is not in the history".to_string())
    })?;
    Ok(Compacted {
        compaction: recorded(entry),
        position: RowPosition(store.last_log_row(id).await?.unwrap_or(0)),
    })
}
