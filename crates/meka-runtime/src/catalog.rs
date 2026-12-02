//! The catalog: the one door for a stored session, resident here or dormant.
//!
//! A read never makes a session resident, never takes its lock and never waits on its mailbox:
//! what only the session's task knows is read from [`Live`], which the registry hands out, and the
//! rest from the session's rows. An edit goes through the session's task when the session is
//! resident here, sent under the registry's lock; when it is dormant the edit holds a claim on it
//! in the registry, which an opening waits behind, and its lock, for the length of the edit;
//! another process holding it refuses every edit but a label's.

use std::{future::Future, num::NonZeroU32, sync::Arc, time::Duration};

use chrono::{DateTime, Utc};
use meka_base::{
    conversation::{AnnotatedView, CompactionRecord, Message, materialize_annotated},
    error::{MekaError, Result},
    inbox::InboxItem,
    permission::Permission,
    turn::TurnRecord,
};
/// A stored session's row as a listing reads it: its id, title and directories, the profile,
/// project and level it runs on, and when it was made and changed.
pub use meka_store::SessionSummary;
/// Whether a stored session was spawned, and by whom, as its row records it: what
/// [`Catalog::spawn_terms`] answers, and what a refusal of a sub-agent's session is worded
/// from.
pub use meka_store::SpawnTerms;
/// The name an image's bytes are filed under, which [`Catalog::blob`] serves them by.
pub use meka_store::content_hash;
pub use meka_store::{
    SessionFilter, SessionSweep,
    export::{MAX_IMPORT_SESSIONS, SessionExport, parse_session_export},
};
use meka_store::{SessionReach, Store};
use tokio::{sync::oneshot, task::AbortHandle};
use uuid::Uuid;

use super::{
    assembly::{Assembly, refuse_a_spawned_session, release_what_the_deleted_held},
    edits::{self, Compact, Compacted, Fork, ForkedCopy, RewindTo, Rewound, Transcript},
    event::{
        InboxChange, ProfileFit, RowPosition, SessionRecord, SessionSettings, SessionState,
        Withdrawal,
    },
    handle::{
        ContextGauge, Enqueued, Live, NewInboxItem, Pending, SessionHandle, SettingChange, Stopped,
        answer_later, reply,
    },
    history::{HistoryEdge, HistoryPage, history, written_at},
    process::{
        Claim, OpenOptions, Route, Runtime, Tree, behind, never_served, past_a_probe,
        refuse_a_disabled_level, session_row, settings_of,
    },
    session::{
        Checked, Checking, ROW_READ_AGAIN, check_change, leave_item, owned_item, take_back_item,
        tree_ids,
    },
    stream::{ProcessEvent, Sharing},
    watcher::Waiting,
};

impl Runtime {
    /// The stored sessions, resident here or dormant.
    pub fn catalog(&self) -> Catalog {
        Catalog {
            runtime: self.clone(),
        }
    }
}

/// The door for stored sessions. Every operation answers with a [`Pending`], sent when it is
/// called.
#[derive(Clone)]
pub struct Catalog {
    runtime: Runtime,
}

// What the catalog takes and answers.

/// Which page of a listing to read.
#[derive(Debug, Clone, Default)]
pub struct Page {
    /// How many sessions at most: none for every one.
    pub limit: Option<NonZeroU32>,
    /// Where the page before it ended.
    pub after: Option<SessionCursor>,
    /// How many characters of a title derived from a session's first words are kept: none, the
    /// width every wire carries ([`meka_base::conversation::TITLE_CHARS`]). A title a person set
    /// is kept whole.
    pub title_chars: Option<usize>,
}

/// Where a listing goes on, as the page before it answered: opaque, and refused when it is not one
/// a listing issued.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionCursor(pub String);

/// A page of sessions, in the listing's order.
#[derive(Debug, Clone)]
pub struct SessionPage {
    pub sessions: Vec<Listed>,
    /// Where the next page begins, when sessions remain.
    pub next: Option<SessionCursor>,
}

/// A session as a listing shows it: its record, and what its task shows when it is resident here.
#[derive(Debug, Clone)]
pub struct Listed {
    pub record: SessionRecord,
    /// None for a session not resident here, or leaving.
    pub live: Option<Live>,
    /// How many inbox items wait for the session, as the store counts them when it is shown,
    /// resident here or not; none in a listing, which counts nothing per row.
    pub inbox_pending: Option<u64>,
}

/// What an import wrote: its root's new id, and how many sessions it wrote.
#[derive(Debug, Clone)]
pub struct Imported {
    pub root: Uuid,
    /// Every session written, the root and its sub-agents', whether or not it read back.
    pub written: usize,
}

/// What a deletion of several sessions answered: each one's outcome, in the order they were named,
/// and the merge of the search index after them, made when any went.
#[derive(Debug)]
pub struct Deletions {
    pub outcomes: Vec<Result<()>>,
    pub merged: Result<()>,
}

/// A session a search found, with the words it was found by.
#[derive(Debug, Clone)]
pub struct SessionHit {
    pub session: Listed,
    /// The line of the best-matching message that holds a term; none for a session found by its
    /// title alone.
    pub excerpt: Option<String>,
    /// The position of the message the excerpt was taken from.
    pub excerpt_at: Option<RowPosition>,
}

/// What the model sees of a session now, measured.
#[derive(Debug, Clone)]
pub struct ContextView {
    /// The conversation's position as the context was read, which an edit's precondition names.
    pub position: RowPosition,
    /// Every message of the context, in the order the model reads them.
    pub messages: Vec<ContextEntry>,
    pub gauge: ContextGauge,
    /// The share of the window at which the session compacts itself; none when it does not.
    pub compact_at_percent: Option<u64>,
    /// How many times the session has been compacted.
    pub generation: u64,
}

/// A message of the context, stamped with the history entry it shows.
#[derive(Debug, Clone)]
pub struct ContextEntry {
    /// The entry it shows: its own row, the row a copy a compaction kept stands for, or a
    /// summary's compaction.
    pub position: RowPosition,
    /// When the entry it shows was said.
    pub at: DateTime<Utc>,
    /// The turn that said it; none on a summary, which stands for the turns before it.
    pub turn_id: Option<Uuid>,
    pub message: Arc<Message>,
    /// On a summary alone: the compaction that wrote it.
    pub summary: Option<Summary>,
}

/// The compaction a summary stands for, and which it was, counting from 1.
#[derive(Debug, Clone)]
pub struct Summary {
    pub record: CompactionRecord,
    pub generation: u64,
}

/// A page of a session's turns, newest first.
#[derive(Debug, Clone)]
pub struct TurnsPage {
    pub turns: Vec<TurnRecord>,
    /// The turn to read before for the next page, when turns remain.
    pub next_before: Option<Uuid>,
}

/// The bytes behind an image block of a session's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Blob {
    pub media_type: String,
    pub bytes: Vec<u8>,
}

/// What an import binds that its archive does not carry: the profile every session it holds takes,
/// none for the one each records, else the configured default; and the level its root sessions
/// start at, none for the configured one.
#[derive(Debug, Clone, Default)]
pub struct ImportBinding {
    pub profile: Option<String>,
    pub level: Option<Permission>,
}

/// Whether the profile `name` reads images as `providers` configure it now, none when it cannot
/// serve: the one answer every record gives, the session's own and the catalog's of a dormant one.
pub(super) fn profile_fit(providers: &meka_provider::ProviderRegistry, name: &str) -> ProfileFit {
    ProfileFit {
        // Why a profile cannot serve is the refusal of the turn that would run on it, which
        // resolves the profile again; a door that refused its image would name a remedy that
        // cannot work.
        reads_images: providers.reads_images(name).ok(),
    }
}

// The reads.

impl Catalog {
    /// A page of the sessions `filter` keeps, each with what its task shows when it is resident
    /// here.
    pub fn list(&self, filter: SessionFilter, page: Page) -> Pending<SessionPage> {
        let catalog = self.clone();
        answered(async move {
            let filter = canonical(filter);
            let (rows, next) = catalog
                .store()
                .list_sessions_titled_within(
                    page.limit.map_or(0, NonZeroU32::get),
                    page.after.as_ref().map(|after| after.0.as_str()),
                    &filter,
                    page.title_chars
                        .unwrap_or(meka_base::conversation::TITLE_CHARS),
                )
                .await?;
            Ok(SessionPage {
                sessions: rows.into_iter().map(|row| catalog.listed(row)).collect(),
                next: next.map(SessionCursor),
            })
        })
    }

    /// The session updated last, on `project` when one is named, that is no sub-agent's: what `-c`
    /// continues. Not the head of [`Self::list`], which puts a pinned session first. None in a
    /// store with no such session.
    pub fn latest(&self, project: Option<&str>) -> Pending<Option<Uuid>> {
        let catalog = self.clone();
        let project = project.map(str::to_string);
        answered(async move { catalog.store().last_session_id(project.as_deref()).await })
    }

    /// The sessions whose words match `query`, best first, at most `limit`, among those `filter`
    /// keeps. The working directory of a listing and a search is filtered by its canonical
    /// spelling, as every session records it.
    pub fn search(
        &self,
        query: &str,
        filter: SessionFilter,
        limit: usize,
    ) -> Pending<Vec<SessionHit>> {
        let catalog = self.clone();
        let query = query.to_string();
        answered(async move {
            let found = catalog
                .store()
                .search_sessions(&query, limit, SessionReach::Store(canonical(filter)))
                .await?;
            Ok(found
                .into_iter()
                .map(|found| SessionHit {
                    session: catalog.listed(found.session),
                    excerpt: found.excerpt,
                    excerpt_at: found.excerpt_position.map(RowPosition),
                })
                .collect())
        })
    }

    /// Session `id`, as a listing shows it, with how many inbox items wait for it.
    pub fn show(&self, id: Uuid) -> Pending<Listed> {
        let catalog = self.clone();
        answered(async move {
            let listed = catalog.listed(session_row(catalog.store(), id).await?);
            let pending = catalog.store().inbox_store().pending_count(id).await?;
            Ok(Listed {
                inbox_pending: Some(pending),
                ..listed
            })
        })
    }

    /// Every stored session's id, the sub-agents' with them: what an id a person types is resolved
    /// among, and so what a listing's shortened ids are sized against.
    pub fn ids(&self) -> Pending<Vec<String>> {
        let catalog = self.clone();
        answered(async move { catalog.store().all_session_ids().await })
    }

    /// Whether session `id` was spawned, as its row records it, and by whom: none for a root's row
    /// and for no row. Asked where a sub-agent's session is refused what a root's is given.
    pub fn spawn_terms(&self, id: Uuid) -> Pending<Option<meka_store::SpawnTerms>> {
        let catalog = self.clone();
        answered(async move { catalog.store().spawn_terms(id).await })
    }

    /// A page of session `id`'s history, from its rows: what the session's task holds of it is
    /// what it published from them.
    pub fn history(&self, id: Uuid, edge: HistoryEdge, limit: usize) -> Pending<HistoryPage> {
        let catalog = self.clone();
        answered(async move {
            catalog.require(id).await?;
            history(catalog.store(), id, edge, limit).await
        })
    }

    /// What the model sees of session `id` now, from its rows; and how full it is, from what its
    /// task shows when it is resident here, else from its row's profile.
    pub fn context(&self, id: Uuid) -> Pending<ContextView> {
        let catalog = self.clone();
        answered(async move {
            catalog.require(id).await?;
            let store = catalog.store();
            let (position, messages) = context_messages(store, id).await?;
            let generation = store.count_compactions(id).await?;
            let gauge = catalog.gauge(id).await?;
            let options = &catalog.assembly().agent_options;
            Ok(ContextView {
                position,
                messages,
                gauge,
                compact_at_percent: options
                    .auto_compact
                    .then_some(options.context_ceiling_percent),
                generation,
            })
        })
    }

    /// A page of session `id`'s turns, newest first, at most `limit`, before the turn `before`
    /// when one is named.
    pub fn turns(&self, id: Uuid, before: Option<Uuid>, limit: usize) -> Pending<TurnsPage> {
        let catalog = self.clone();
        answered(async move {
            catalog.require(id).await?;
            let limit = u32::try_from(limit).unwrap_or(u32::MAX);
            let (turns, next_before) = catalog
                .store()
                .turn_store()
                .list_turns(id, limit, before)
                .await?;
            Ok(TurnsPage { turns, next_before })
        })
    }

    /// Turn `turn` of session `id`. A turn announced with no row, the store having refused it, is
    /// the one in flight that the session's task shows.
    pub fn turn(&self, id: Uuid, turn: Uuid) -> Pending<TurnRecord> {
        let catalog = self.clone();
        answered(async move {
            catalog.require(id).await?;
            match catalog.store().turn_store().get_turn(id, turn).await? {
                Some(record) => Ok(record),
                None => catalog
                    .in_flight(id, turn)
                    .ok_or(MekaError::TurnNotFound { turn }),
            }
        })
    }

    /// The bytes behind image `hash`, when a message of session `id` holds it.
    pub fn blob(&self, id: Uuid, hash: &str) -> Pending<Blob> {
        let catalog = self.clone();
        let hash = hash.to_string();
        answered(async move {
            match catalog.store().load_session_blob(id, &hash).await? {
                Some(blob) => Ok(Blob {
                    media_type: blob.media_type,
                    bytes: blob.bytes,
                }),
                None => Err(MekaError::BlobNotFound { hash }),
            }
        })
    }

    /// The items open in session `id`'s inbox, oldest first, from the store: what waits for a
    /// session is its rows, resident or not.
    pub fn inbox(&self, id: Uuid) -> Pending<Vec<InboxItem>> {
        let catalog = self.clone();
        answered(async move {
            catalog.require(id).await?;
            catalog.store().inbox_store().list_open(id).await
        })
    }

    // What the reads share.

    pub(super) fn store(&self) -> &Store {
        &self.assembly().store
    }

    fn assembly(&self) -> &Assembly {
        self.runtime.assembly()
    }

    /// Refused as [`MekaError::SessionNotFound`] unless the store has session `id`.
    async fn require(&self, id: Uuid) -> Result<()> {
        if self.store().session_exists(id).await? {
            Ok(())
        } else {
            Err(MekaError::SessionNotFound(id))
        }
    }

    /// The session `row` is, as a listing shows it: with what its task shows, its settings
    /// included, when it is resident here, read without a command; from `row` itself otherwise,
    /// and while its opening has not ended. Asks the store nothing more.
    fn listed(&self, row: SessionSummary) -> Listed {
        let live = self
            .runtime
            .lookup_in(row.id, Tree::WithChildren)
            .map(|(_, live)| live);
        let settings = match live.as_ref().and_then(|live| live.settings.clone()) {
            Some(settings) => settings,
            None => settings_of(&row, &self.assembly().config),
        };
        Listed {
            record: self.record(settings, Some(row)),
            live,
            inbox_pending: None,
        }
    }

    /// The record of the session `row` is, its settings as the row has them: a dormant one's.
    pub(super) fn record_of(&self, row: SessionSummary) -> SessionRecord {
        self.record(settings_of(&row, &self.assembly().config), Some(row))
    }

    /// A session's record, its profile judged as the installation configures it now.
    fn record(&self, settings: SessionSettings, row: Option<SessionSummary>) -> SessionRecord {
        SessionRecord {
            profile: profile_fit(&self.assembly().providers, &settings.profile),
            settings,
            row,
        }
    }

    /// How full session `id`'s context is: as the engine's cells hold it when the session is
    /// resident here and open; for a dormant one, or one still opening, only the window of the
    /// profile its row names, since nothing here measured what its context holds.
    async fn gauge(&self, id: Uuid) -> Result<ContextGauge> {
        if let Some((_, live)) = self.runtime.lookup_in(id, Tree::WithChildren)
            && live.settings.is_some()
        {
            return Ok(live.gauge);
        }
        let window = self
            .store()
            .recorded_profile(id)
            .await?
            .and_then(|profile| {
                meka_provider::profile_context_window(&self.assembly().providers, &profile)
            })
            .filter(|window| *window > 0);
        Ok(ContextGauge {
            window,
            ..ContextGauge::UNMEASURED
        })
    }

    /// Turn `turn` as the record of the turn in flight on session `id`, when its task shows it.
    fn in_flight(&self, id: Uuid, turn: Uuid) -> Option<TurnRecord> {
        let (_, live) = self.runtime.lookup_in(id, Tree::WithChildren)?;
        let opening = live.turn.filter(|opening| opening.turn_id == turn)?;
        Some(TurnRecord {
            id: opening.turn_id,
            source: opening.source,
            started_at: opening.started_at.to_rfc3339(),
            permission: opening.permission,
            ended_at: None,
            status: None,
            stop_reason: None,
            error: None,
            reason: None,
            profile: None,
            usage: Default::default(),
        })
    }
}

// The edits.

impl Catalog {
    /// Change a setting of session `id`, answered with its record after it. Resident here, by the
    /// session's own command, ordered with its turns. Dormant, by the same check without the
    /// cells, then the row under the session's lock; a label needs no lock, and is changed on a
    /// session another process holds too. Nothing a dormant session's change moves is published on
    /// a session's feed: there is none.
    pub fn set(&self, id: Uuid, change: SettingChange) -> Pending<SessionRecord> {
        self.set_all(id, vec![change])
    }

    /// Change several settings of session `id` at once, all or none, answered with its record
    /// after them: each is checked as [`Self::set`] checks one, all of them before anything is
    /// written, and the row is written once and one record told. Dormant, the session's lock is
    /// taken once, and not at all when every change is a label.
    pub fn set_all(&self, id: Uuid, changes: Vec<SettingChange>) -> Pending<SessionRecord> {
        let changed = self.change_settings(id, changes);
        let runtime = self.runtime.clone();
        answered(async move {
            let (record, untold) = changed.await?;
            if untold {
                runtime.announce(ProcessEvent::Session(Box::new(record.clone())));
            }
            Ok(record)
        })
    }

    /// [`Self::set_all`], the session then opened here as `options` asks, a dormant session's
    /// change told once it is open, as [`Self::fork_and_open`] tells its copy. The change comes
    /// first, so a change refused opens nothing. Answered with the record after the change and how
    /// the opening went; the change of a session that cannot be opened is told all the same.
    pub fn set_all_and_open(
        &self,
        id: Uuid,
        changes: Vec<SettingChange>,
        options: OpenOptions,
    ) -> Pending<(SessionRecord, Result<()>)> {
        let changed = self.change_settings(id, changes);
        let runtime = self.runtime.clone();
        answered(async move {
            let (record, untold) = changed.await?;
            let told = untold.then(|| ProcessEvent::Session(Box::new(record.clone())));
            let opened = open_then_tell(&runtime, id, options, told).await;
            Ok((record, opened))
        })
    }

    /// The change [`Self::set_all`] makes, answered with the record after it and whether that
    /// record is the caller's to tell: a dormant session's whose row changed. A session resident
    /// here tells its own.
    fn change_settings(
        &self,
        id: Uuid,
        changes: Vec<SettingChange>,
    ) -> Pending<(SessionRecord, bool)> {
        let sent = changes.clone();
        self.edit(
            id,
            move |handle| {
                let changed = handle.set_all(sent.clone());
                answered(async move { Ok((changed.await?, false)) })
            },
            move |catalog, claim| async move { catalog.set_dormant(claim, id, changes).await },
        )
    }

    /// Stop the turn of session `id`, only if it is `turn` when one is named, as somebody asking
    /// ([`SessionHandle::stop`]): by the session's own command when it is resident here, leaving or
    /// not; nothing to stop otherwise, whatever another process runs. A session still opening runs
    /// nothing yet, and one that closes under the stop ran nothing more, so both are answered as a
    /// dormant one: an opening's refusal is never a stop's answer. A sub-agent's session is
    /// answered as a dormant one too: only its parent drives it.
    pub fn stop(&self, id: Uuid, turn: Option<Uuid>) -> Pending<Stopped> {
        let sent = self
            .runtime
            .send_if_resident_in(id, Tree::Roots, |handle| {
                (handle.live().state != SessionState::Opening).then(|| handle.stop(turn))
            })
            .flatten();
        answered(async move {
            match sent {
                Some(sent) => match sent.await {
                    Err(MekaError::SessionClosed) => Ok(Stopped { turn: None }),
                    stopped => stopped,
                },
                None => Ok(Stopped { turn: None }),
            }
        })
    }

    /// Take session `id`'s conversation back to `to`, unless it has moved past `unless_changed`:
    /// by the session's own command, which publishes it, when it is resident here; on its rows
    /// under its lock otherwise, a sub-agent's too.
    pub fn rewind(
        &self,
        id: Uuid,
        to: RewindTo,
        unless_changed: Option<RowPosition>,
    ) -> Pending<Rewound> {
        self.edit(
            id,
            move |handle| handle.rewind(to, unless_changed),
            move |catalog, mut claim| async move {
                catalog.require(id).await?;
                let whose = whose(catalog.store(), id).await?;
                claim.hold(lock_dormant(catalog.store(), id).await?);
                let (rewound, offered) =
                    edits::rewind_rows(catalog.store(), id, to, unless_changed).await?;
                for change in offered
                    .into_iter()
                    .filter_map(InboxChange::when_its_state_changed)
                {
                    catalog.runtime.announce(ProcessEvent::Inbox {
                        session: id,
                        whose,
                        change,
                    });
                }
                match session_row(catalog.store(), id).await {
                    Ok(row) => catalog
                        .runtime
                        .announce(ProcessEvent::Session(Box::new(catalog.record_of(row)))),
                    Err(error) => {
                        tracing::warn!(
                            "failed to read the row of session {id} it rewound: {error}"
                        );
                    }
                }
                Ok(rewound)
            },
        )
    }

    /// Copy session `id` as `fork` asks, answered with the copy's record, the copy let go: by the
    /// session's own command when it is resident here; held still by its lock otherwise, a
    /// sub-agent's too, whose copy is one.
    pub fn fork(&self, id: Uuid, fork: Fork) -> Pending<SessionRecord> {
        let forked = self.copy_session(id, fork);
        let runtime = self.runtime.clone();
        answered(async move {
            let ForkedCopy { record, claim } = forked.await?;
            // Let go: an opening asked for meanwhile takes the lock over.
            drop(claim);
            runtime.announce(ProcessEvent::SessionCreated(Box::new(record.clone())));
            Ok(record)
        })
    }

    /// [`Self::fork`] for a caller that goes on in the copy, the one door for such a fork, refused
    /// as it is: the copy is opened here as `options` asks, its lock handed from the fork to the
    /// opening and never let go between the two, and is open here before it is told created,
    /// since a host reads a session's record when it is told it and a held session's record says
    /// more. An opening of the copy another caller here asked for first is the one handed out.
    /// Answered with the copy's record, or with why the copy could not be opened, the copy then
    /// taken back under the lock the failed opening leaves: deleted before anything is told of it,
    /// since nobody could use an id nothing opens and a caller that retries would multiply it. A
    /// copy whose delete fails stays, and is told created as [`Self::fork`] tells one.
    pub fn fork_and_open(
        &self,
        id: Uuid,
        fork: Fork,
        options: OpenOptions,
    ) -> Pending<Result<SessionRecord>> {
        let forked = self.copy_session(id, fork);
        let catalog = self.clone();
        answered(async move {
            let ForkedCopy {
                record: copy,
                claim,
            } = forked.await?;
            let Some(id) = copy.id() else {
                return Ok(Ok(copy));
            };
            let told = ProcessEvent::SessionCreated(Box::new(copy.clone()));
            // Asked for while the claim holds the copy, so the opening waits behind it and takes
            // over the lock it leaves.
            let lock_left = claim.as_ref().and_then(Claim::lock_left);
            let opening = catalog.runtime.session_with(id, options);
            drop(claim);
            let Err(refused) = opening.status().await else {
                catalog.runtime.announce(told);
                return Ok(Ok(copy));
            };
            let held = lock_left.and_then(|left| meka_base::sync::lock(&left).take());
            let taken_back = match held {
                Some(lock) => catalog.take_back(id, lock).await,
                None => catalog.delete_telling(id, false).await,
            };
            if let Err(error) = taken_back {
                tracing::warn!("failed to take back fork {id} that could not be opened: {error}");
                catalog.runtime.announce(told);
            }
            Ok(Err(refused))
        })
    }

    /// Take back `id`, a fork's copy whose refused opening left its `lock` with the fork: deleted
    /// through the holder's door under it, never let go first, so no other process takes the copy
    /// in between. A copy has no sub-agents, so its row is its tree.
    async fn take_back(&self, id: Uuid, lock: meka_base::fs::FileLock) -> Result<()> {
        #[cfg(test)]
        self.held_dormant(id).await;
        let deleted = self.store().delete_session(id).await;
        drop(lock);
        self.let_go_of_what_the_deleted_held().await;
        if !deleted? {
            return Err(MekaError::SessionNotFound(id));
        }
        Ok(())
    }

    /// The copy [`Self::fork`] makes, told nothing, under the claim that holds it.
    fn copy_session(&self, id: Uuid, fork: Fork) -> Pending<ForkedCopy> {
        let sent = fork.clone();
        self.edit(
            id,
            move |handle| handle.fork(sent.clone()),
            move |catalog, mut claim| async move {
                catalog.require(id).await?;
                let store = catalog.store();
                claim.hold(lock_dormant(store, id).await?);
                let forked = edits::fork(
                    store,
                    id,
                    fork,
                    meka_store::SourceLock::HeldByCaller,
                    Some(claim.claimant()),
                )
                .await?;
                let settings = settings_of(&forked.row, &catalog.assembly().config);
                Ok(ForkedCopy {
                    record: catalog.record(settings, Some(forked.row)),
                    claim: forked.claim,
                })
            },
        )
    }

    /// Session `id`'s archive: made while the session stands still, by its own command when it
    /// is resident here, under its lock otherwise.
    pub fn export(&self, id: Uuid) -> Pending<SessionExport> {
        self.edit(
            id,
            SessionHandle::export,
            move |catalog, mut claim| async move {
                catalog.require(id).await?;
                claim.hold(lock_dormant(catalog.store(), id).await?);
                meka_store::export::build_session_export(catalog.store(), id).await
            },
        )
    }

    /// Session `id`'s transcript, its history as recorded and its scratchpad entries, read while
    /// the session stands still as its archive is: by its own command when it is resident here,
    /// under its lock otherwise.
    pub fn transcript(&self, id: Uuid) -> Pending<Transcript> {
        self.edit(
            id,
            SessionHandle::transcript,
            move |catalog, mut claim| async move {
                catalog.require(id).await?;
                claim.hold(lock_dormant(catalog.store(), id).await?);
                edits::transcript(catalog.store(), id).await
            },
        )
    }

    /// Delete session `id` with every row of its tree, answered once it is gone: by the session's
    /// own command when it is resident here, which waits for what it runs and deletes its rows as
    /// it closes; through the store's door that refuses a session someone holds otherwise, a
    /// sub-agent's too. Each row is told deleted as the write lands.
    pub fn delete(&self, id: Uuid) -> Pending<()> {
        self.delete_telling(id, true)
    }

    /// [`Self::delete`], the rows deleted dormant told deleted only when `tell`: a fork's copy
    /// taken back was told created to nobody. One resident here tells its own as it closes.
    fn delete_telling(&self, id: Uuid, tell: bool) -> Pending<()> {
        self.edit(
            id,
            SessionHandle::delete,
            move |catalog, claim| async move {
                // Kept to the end: an opening here, another edit and a shutdown wait behind it.
                let _claim = claim;
                let store = catalog.store();
                let removed = if tell {
                    tree_ids(store, id).await
                } else {
                    Vec::new()
                };
                #[cfg(test)]
                catalog.held_dormant(id).await;
                // Not held by the claim: the store locks the tree itself, and a lock this process
                // held would refuse it.
                if !past_a_probe(|| store.delete_session_unless_attached(id)).await? {
                    return Err(MekaError::SessionNotFound(id));
                }
                catalog.let_go_of_what_the_deleted_held().await;
                for id in removed {
                    catalog
                        .runtime
                        .announce(ProcessEvent::SessionDeleted { id });
                }
                Ok(())
            },
        )
    }

    /// Delete each of `ids` as [`Self::delete`] deletes one, one after another in the order given,
    /// answered with each one's outcome in its place: a refusal stops nothing after it. Then, when
    /// any went, the search index is merged, so the words of what went leave the store's storage
    /// as well as its answers.
    pub fn delete_each(&self, ids: Vec<Uuid>) -> Pending<Deletions> {
        let catalog = self.clone();
        answered(async move {
            let mut outcomes = Vec::with_capacity(ids.len());
            for id in ids {
                outcomes.push(catalog.delete(id).await);
            }
            let merged = if outcomes.iter().any(Result::is_ok) {
                catalog.store().optimize_search_index().await
            } else {
                Ok(())
            };
            Ok(Deletions { outcomes, merged })
        })
    }

    /// Delete every session nobody holds, in this process or another, each with its tree, answered
    /// with how many went and how many were left for being held; the store merges the search index
    /// once any went. Told nothing on the process stream: the sweep answers no ids.
    pub fn delete_all(&self) -> Pending<SessionSweep> {
        let catalog = self.clone();
        answered(async move {
            let swept = catalog.store().delete_all_sessions().await;
            catalog.let_go_of_what_the_deleted_held().await;
            swept
        })
    }

    /// Delete every root session no turn has touched within `window`, neither pinned nor holding a
    /// schedule, that nobody holds, each with its tree, answered and told as [`Self::delete_all`]
    /// is.
    pub fn delete_unused_for(&self, window: Duration) -> Pending<SessionSweep> {
        let catalog = self.clone();
        answered(async move {
            let swept = catalog.store().delete_expired_sessions(window).await;
            catalog.let_go_of_what_the_deleted_held().await;
            swept
        })
    }

    /// [`release_what_the_deleted_held`] on this process's MCP client: after each deletion the
    /// catalog makes, a sweep's whether or not it finished, since one that failed partway may have
    /// deleted some.
    async fn let_go_of_what_the_deleted_held(&self) {
        release_what_the_deleted_held(self.store(), self.assembly().mcp_manager.as_deref()).await;
    }

    /// Leave `item` for session `id`, answered with it as the store has it: by the session's own
    /// command when it is resident here; on a dormant one under its lock, then told on the process
    /// stream and to what waits for sessions, once the claim is let go, which opens its turn where
    /// the process opens turns. Refused as locked when another process holds the session, and as
    /// not drivable for a sub-agent's, at work here or not: its parent reaches it by its own door.
    pub fn enqueue(&self, id: Uuid, item: NewInboxItem) -> Pending<Enqueued> {
        let catalog = self.clone();
        answered(async move {
            // Ahead of the route, which reaches a sub-agent at work here as any session: only its
            // parent's call runs its turns. Its spawn terms never move, so nothing between this
            // and the write makes it one.
            refuse_a_spawned_session(catalog.store(), Some(id)).await?;
            catalog.enqueue_routed(id, item).await
        })
    }

    /// [`Self::enqueue`] past its refusal of a sub-agent's session.
    fn enqueue_routed(&self, id: Uuid, item: NewInboxItem) -> Pending<Enqueued> {
        let sent = item.clone();
        self.edit(
            id,
            move |handle| handle.enqueue(sent.clone()),
            move |catalog, mut claim| async move {
                catalog.require(id).await?;
                let store = catalog.store();
                claim.hold(lock_dormant(store, id).await?);
                let enqueued = leave_item(store, id, item).await?;
                // An opening the watcher makes would wait behind the claim.
                drop(claim);
                // A root's: a spawned session is refused ahead of the route.
                if !enqueued.replayed {
                    catalog.runtime.announce(ProcessEvent::Inbox {
                        session: id,
                        whose: Sharing::Root,
                        change: InboxChange::arrived(enqueued.item.clone(), None),
                    });
                    catalog.runtime.tell(id, Waiting::Item);
                }
                Ok(enqueued)
            },
        )
    }

    /// Take back `item` of session `id`, answered with it as the store left it: by the session's
    /// own command when it is resident here; otherwise with no lock, on a session another process
    /// holds too, since the store takes it back in one step a turn's take cannot split, and told
    /// on the process stream.
    pub fn withdraw(&self, id: Uuid, item: Uuid) -> Pending<InboxItem> {
        self.edit(
            id,
            move |handle| handle.withdraw(item),
            move |catalog, claim| async move {
                // Kept to the end: an opening here, another edit and a shutdown wait behind it.
                let _claim = claim;
                catalog.require(id).await?;
                let store = catalog.store();
                owned_item(store, id, item).await?;
                let whose = whose(store, id).await?;
                #[cfg(test)]
                catalog.held_dormant(id).await;
                let after = take_back_item(store, item).await?;
                catalog.runtime.announce(ProcessEvent::Inbox {
                    session: id,
                    whose,
                    change: InboxChange::withdrawn(after.clone(), Withdrawal::Asked),
                });
                Ok(after)
            },
        )
    }

    /// Recreate the sessions of `archive` under new ids, bound as `bind` says, answered with the
    /// root's new id and how many sessions were written, each told created once, the root first.
    /// Every refusal comes before the write: settings that did not resolve, whose level and
    /// profiles are a placeholder's, a level not enabled here, and what the store's planner refuses
    /// (a format it cannot bring forward, no session, an id twice, a profile or a project this
    /// installation lacks). A row that cannot be read back after the write is not told and is
    /// logged, as the import that wrote it cannot be answered as one that did not; the root and the
    /// count are what was written.
    pub fn import(&self, archive: SessionExport, bind: ImportBinding) -> Pending<Imported> {
        let catalog = self.clone();
        answered(async move {
            let config = &catalog.assembly().config;
            config.require_readable_config()?;
            let level = bind.level.unwrap_or(config.permission);
            refuse_a_disabled_level(config, level)?;
            let store = catalog.store();
            let served = catalog.assembly().providers.catalog();
            let plan =
                meka_store::export::plan_import(archive, meka_store::export::ImportInstallation {
                    selected: bind.profile.as_deref(),
                    default: served.default_profile.as_deref().ok(),
                    configured: Some(&served.profiles),
                    projects: store.project_names().await?,
                    permission: level,
                    approvals: config.approvals,
                    accept_directory: meka_base::workspace::judge_directory,
                })?;
            // Parents first, as the store writes them, and the root ahead of them all: a session
            // whose parent the archive lacks may be listed ahead of it.
            let mut imported: Vec<Uuid> = plan.records.iter().map(|record| record.new_id).collect();
            if let Some(at) = imported.iter().position(|id| *id == plan.root_new_id) {
                let root = imported.remove(at);
                imported.insert(0, root);
            }
            let root = plan.root_new_id;
            let written = imported.len();
            store.import_sessions(plan.records, plan.blobs).await?;
            for id in imported {
                match session_row(store, id).await {
                    Ok(row) => {
                        let record = catalog.record(settings_of(&row, config), Some(row));
                        catalog
                            .runtime
                            .announce(ProcessEvent::SessionCreated(Box::new(record)));
                    }
                    Err(error) => {
                        tracing::warn!(
                            "imported session {id}, and failed to read it back: {error}"
                        );
                    }
                }
            }
            Ok(Imported { root, written })
        })
    }

    /// Compact session `id`'s conversation between turns, which needs the engine, so the session
    /// is made resident for it: a turn of its own, sent as this is called and answered once it has
    /// ended. One sent to a session that closed without beginning it is sent to the session again.
    pub fn compact(&self, id: Uuid, compact: Compact) -> Pending<Compacted> {
        let runtime = self.runtime.clone();
        let mut sent = runtime.session(id).compact(compact.clone());
        answered(async move {
            loop {
                match sent.await {
                    Err(MekaError::SessionClosed) => {
                        sent = runtime.session(id).compact(compact.clone());
                    }
                    compacted => return compacted,
                }
            }
        })
    }

    /// The change of a dormant session's setting, under `claim`: checked before its lock is taken,
    /// so a sub-agent's is refused as that and a refused change touches nothing; then, for all but
    /// a label, its lock, held to the end, refused as [`MekaError::SessionLocked`] while another
    /// process holds it; then the row, written unless it says so already. Answered with the record
    /// after it and whether the row changed, which the caller tells once the claim is let go. A
    /// write that lands is a change made, whatever the read of the row after it answers: the
    /// record is then answered without its row, as the change leaves the settings, and told with
    /// its row once the row reads ([`Self::tell_once_the_row_reads`]).
    async fn set_dormant(
        &self,
        mut claim: Claim,
        id: Uuid,
        changes: Vec<SettingChange>,
    ) -> Result<(SessionRecord, bool)> {
        let store = self.store();
        let config = &self.assembly().config;
        self.require(id).await?;
        let profiles = self.runtime.profiles_for(id);
        let labels = changes.iter().all(SettingChange::is_label);
        let mut checked = Vec::with_capacity(changes.len());
        for change in changes {
            checked.push(
                check_change(change, Checking {
                    idle: true,
                    enabled: config.enabled_permissions,
                    profiles: &profiles,
                    store,
                    session: Some(id),
                })
                .await?,
            );
        }
        if !labels {
            claim.hold(lock_dormant(store, id).await?);
        }
        // Asked of the row's own columns, as a resident session asks it of its row: the settings
        // read from a row give one that records no level the level it would run at.
        let before = session_row(store, id).await?;
        let changes = !Checked::recorded_all(&checked, &before);
        if changes {
            store
                .update_session(id, Checked::patch_all(&checked))
                .await?;
        }
        match session_row(store, id).await {
            Ok(row) => Ok((self.record(settings_of(&row, config), Some(row)), changes)),
            // Answered as an error, the change would be one its caller makes again, which finds
            // the row recording it and tells nobody.
            Err(error) if changes => {
                tracing::warn!(
                    "failed to read session {id}'s row after a change; its record is told once \
                     the row reads: {error}"
                );
                self.tell_once_the_row_reads(id);
                let settings = Checked::held_all(&checked, &settings_of(&before, config));
                Ok((self.record(settings, None), false))
            }
            Err(error) => Err(error),
        }
    }

    /// Tell session `id`'s record once its row reads, for a change that was written and whose row
    /// could not be read after it: read again on a task of its own, at the pace a resident session
    /// reads its own row again, until the row reads, the session is gone or the process leaves.
    fn tell_once_the_row_reads(&self, id: Uuid) {
        let runtime = self.runtime.downgrade();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(ROW_READ_AGAIN).await;
                let Some(runtime) = runtime.upgrade().filter(|runtime| !runtime.is_leaving())
                else {
                    return;
                };
                let catalog = runtime.catalog();
                match session_row(catalog.store(), id).await {
                    Ok(row) => {
                        let record = catalog.record_of(row);
                        runtime.announce(ProcessEvent::Session(Box::new(record)));
                        return;
                    }
                    Err(MekaError::SessionNotFound(_)) => return,
                    Err(error) => tracing::debug!(
                        "failed again to read session {id}'s row after a change: {error}"
                    ),
                }
            }
        });
    }

    /// An edit of session `id`, routed as it is called, in one step under the registry's lock:
    /// `send` sends it to the session's task when the session is resident here; `dormant` runs it
    /// under a claim when nothing here holds the session; and one that finds the session leaving
    /// or claimed, or whose session closed or failed to open without serving it, is routed again
    /// once that is gone. Never answered [`MekaError::SessionClosed`], nor with an opening's
    /// refusal: the caller named a stored session.
    pub(super) fn edit<T, Dormant>(
        &self,
        id: Uuid,
        send: impl Fn(&SessionHandle) -> Pending<T> + Send + Sync + 'static,
        dormant: impl FnOnce(Self, Claim) -> Dormant + Send + 'static,
    ) -> Pending<T>
    where
        T: Send + 'static,
        Dormant: Future<Output = Result<T>> + Send + 'static,
    {
        let (answer, pending) = answer_later();
        let (go, routed) = oneshot::channel::<(Result<Route<T>>, AbortHandle)>();
        let catalog = self.clone();
        let send = Arc::new(send);
        let task = tokio::spawn({
            let send = Arc::clone(&send);
            async move {
                let Ok((mut route, task)) = routed.await else {
                    return;
                };
                loop {
                    match route {
                        // Sent behind a release, or into an opening that failed, it was never
                        // served: the session is leaving or gone, so it is routed again, behind
                        // its end, to its rows. A change the session made and could not answer
                        // for is made again there, and writes nothing.
                        Ok(Route::Sent(sent, to)) => match sent.await {
                            answered if never_served(&to, &answered) => {
                                route = catalog.runtime.route(id, &task, &*send);
                            }
                            answered => return reply(answer, answered),
                        },
                        Ok(Route::Claimed(claim)) => {
                            return reply(answer, dormant(catalog, claim).await);
                        }
                        Ok(Route::After(before)) => {
                            behind(&before, catalog.runtime.shutdown_grace()).await;
                            route = catalog.runtime.route(id, &task, &*send);
                        }
                        Err(refused) => return reply(answer, Err(refused)),
                    }
                }
            }
        });
        let task = task.abort_handle();
        let route = self.runtime.route(id, &task, &*send);
        if go.send((route, task)).is_err() {
            tracing::debug!("an edit's task ended before it was routed");
        }
        pending
    }
}

/// What the model sees of session `id` now, from its rows, and the conversation's position as it
/// was read: what the context read answers, and where a rewind to a turn cuts.
pub(super) async fn context_messages(
    store: &Store,
    id: Uuid,
) -> Result<(RowPosition, Vec<ContextEntry>)> {
    let events = store.load_view_events_with_stamps(id).await?;
    // The view's rows run to the end of the log, so the last is the conversation's
    // position.
    let position = events.last().map_or(0, |(stamp, _)| stamp.id);
    let AnnotatedView {
        messages,
        stamps,
        markers,
        ..
    } = materialize_annotated(&events);
    // A copy a compaction kept stands in history for the row it copies, and says itself
    // when and in which turn it was said.
    let originals = store
        .original_positions(
            id,
            stamps.iter().filter_map(|stamp| stamp.copy_of).collect(),
        )
        .await?;
    // Counted below the summary's own boundary, as the history numbers it, so a
    // compaction landing while this is read cannot move the number.
    let summarized_at = stamps
        .iter()
        .zip(&markers)
        .find_map(|(stamp, marker)| marker.as_ref().map(|_| stamp.id));
    let compactions_before = match summarized_at {
        Some(boundary) => store.compactions_before(id, boundary).await?,
        None => 0,
    };
    let messages = messages
        .into_iter()
        .zip(stamps)
        .zip(markers)
        .map(|((message, stamp), marker)| {
            let position = stamp
                .copy_of
                .and_then(|original| originals.get(&original).copied())
                .unwrap_or(stamp.id);
            let (turn_id, said_at) = match stamp.said {
                Some(said) => (said.turn_id, said.created_at),
                None => (stamp.turn_id, stamp.created_at),
            };
            ContextEntry {
                position: RowPosition(position),
                at: written_at(&said_at, position),
                // A summary stands for the turns before it, not for the turn whose
                // compaction wrote it, which a rewind to that turn would otherwise take the
                // summary with.
                turn_id: turn_id.filter(|_| marker.is_none()),
                message: Arc::new(message),
                summary: marker.map(|marker| Summary {
                    record: marker.record,
                    generation: compactions_before.saturating_add(1),
                }),
            }
        })
        .collect();
    Ok((RowPosition(position), messages))
}

/// `filter` with its working directory in the canonical spelling every session records it by.
fn canonical(mut filter: SessionFilter) -> SessionFilter {
    filter.cwd = filter.cwd.as_deref().map(meka_base::workspace::cwd_filter);
    filter
}

/// A dormant edit a test holds: its session, where it says it got there, and what lets it go on.
#[cfg(test)]
pub(super) type HeldDormant = (Uuid, oneshot::Sender<()>, oneshot::Receiver<()>);

#[cfg(test)]
impl Catalog {
    /// Hold the next dormant delete, a fork's take-back among them, or withdrawal of session `id`
    /// once, before its write: answers where it is told it got there, and what lets it go on, by
    /// answering or by being dropped.
    pub(crate) fn hold_dormant_edit_for_test(
        &self,
        id: Uuid,
    ) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (reached, there) = oneshot::channel();
        let (go_on, until) = oneshot::channel();
        self.runtime
            .dormant_holds_for_test()
            .push((id, reached, until));
        (there, go_on)
    }

    /// Wait where a test holds a dormant edit of session `id`, once.
    pub(super) async fn held_dormant(&self, id: Uuid) {
        let held = {
            let mut held = self.runtime.dormant_holds_for_test();
            let at = held.iter().position(|(session, ..)| *session == id);
            at.map(|at| held.swap_remove(at))
        };
        let Some((_, reached, until)) = held else {
            return;
        };
        if reached.send(()).is_err() {
            tracing::debug!("nobody waits for a held edit to get there");
        }
        if until.await.is_err() {
            tracing::debug!("a test let a held edit go by dropping its hold");
        }
    }
}

/// The answer `work` gives, worked out on a task of its own.
fn answered<T: Send + 'static>(
    work: impl Future<Output = Result<T>> + Send + 'static,
) -> Pending<T> {
    let (answer, pending) = answer_later();
    tokio::spawn(async move { reply(answer, work.await) });
    pending
}

/// Open session `id` here as `options` asks, then tell `told`, whether it opened or not: a host
/// reads a session's record when it is told it, and a held session's record says more than a
/// dormant one's. Answered with the opening's refusal, if any.
async fn open_then_tell(
    runtime: &Runtime,
    id: Uuid,
    options: OpenOptions,
    told: Option<ProcessEvent>,
) -> Result<()> {
    let opened = runtime.session_with(id, options).status().await.map(|_| ());
    if let Some(told) = told {
        runtime.announce(told);
    }
    opened
}

/// Session `id`'s lock, for an edit of its rows while nothing here holds it, taken past a probe of
/// it: refused as [`MekaError::SessionLocked`] while another process holds it.
async fn lock_dormant(store: &Store, id: Uuid) -> Result<meka_base::fs::FileLock> {
    past_a_probe(|| std::future::ready(store.lock_session(id))).await
}

/// Whose session `id` is, as its row records it: a sub-agent's when it was spawned, an imported
/// one whose parent did not come with it included. Asked ahead of a write the process stream tells.
pub(super) async fn whose(store: &Store, id: Uuid) -> Result<Sharing> {
    Ok(match store.spawn_terms(id).await? {
        Some(_) => Sharing::Child,
        None => Sharing::Root,
    })
}

#[cfg(test)]
mod tests;
