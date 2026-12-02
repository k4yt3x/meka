//! SQLite-backed session store. The tables this module owns are `sessions` and `messages` for the
//! conversation, `scratchpad_entries` for results too large to keep inline (referenced from the
//! conversation by handle), `account_credentials` and `mcp_credentials` for secrets, and
//! `schedules` and `background_tasks` for work the agent starts and does not wait for. They
//! are not the whole database, and this module does not define them: they and the memory store's
//! tables are created by [`migrations`], the single ledger that also brings an older store forward.
//! `initialize_schema` runs it, then hands the memory search index to
//! `crate::memory::reconcile_index`.
//!
//! `recall_entries` is in the ledger like every other table, but it is read and written on a
//! separate synchronous connection ([`recall::RecallStore`]) because the composer that consumes
//! it walks it on a key press, synchronously.
//!
//! Per-session mutual exclusion is provided by an OS-level file lock ([`FileLock`]) so the
//! kernel reclaims it whenever the holder dies: no PID-aliveness check, no risk of stale locks.
//!
//! On Unix the data directory (`0700`), lock directory (`0700`), and the database file itself
//! (`0600`) are tightened after creation so the persisted OAuth tokens, MCP credentials, and
//! conversation content aren't readable by other local users regardless of the user's umask.

// A test panics on failure by design, so the workspace's `[workspace.lints.clippy]` panic lints
// are relaxed for test builds alone.
#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::unreachable,
        clippy::indexing_slicing,
        clippy::match_wildcard_for_single_variants,
        clippy::significant_drop_tightening,
        clippy::redundant_clone,
        clippy::unused_async
    )
)]

use meka_base::fs::*;

pub mod background;
mod backup;
mod blobs;
pub(crate) mod connection;
mod credentials;
pub mod export;
pub mod inbox;
mod locks;
pub mod memory;
pub mod migrations;
pub mod projects;
pub mod recall;
pub mod schedule;
mod scratchpad;
mod search;
mod sessions;
pub(crate) mod turns;

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use connection::Connection;
use meka_base::{
    clock::Clock,
    error::{MekaError, Result},
};
use rusqlite::OptionalExtension;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use self::backup::*;
// The lock vocabulary is the store's own; only the list below leaves the module.
use self::locks::*;
pub(crate) use self::sessions::ImportedEvent;
pub use self::{
    blobs::content_hash,
    credentials::{
        AuthCredential, CredentialWrite, McpCredential, McpCredentialKind, StoredCredential,
        TokenStore, await_credential_lock, await_mcp_credential_lock,
    },
    locks::SessionLockSlot,
    scratchpad::{RenameOutcome, ScratchpadEntry},
    search::SessionMatch,
    sessions::{
        CompactionRows, ForkOverrides, HistoryEdge, HistoryEntry, HistoryKind, HistoryReply,
        ImportSessionRecord, LoadedConversation, LogRow, RecordedEvent, Rewound, Said, SaidStamp,
        SessionFilter, SessionMetaRow, SessionPatch, SessionReach, SessionSummary, SessionSweep,
        SourceLock, SpawnTerms, Stamped, SubAgentLocks, TurnSweep, is_rewound, normalize_title,
    },
};

#[derive(Clone)]
pub struct Store {
    connection: Arc<Connection>,
    /// What the store reads as now, for every stamp it writes and every due time it compares, and
    /// what each handle it builds on its connection reads.
    clock: Clock,
    lock_dir: PathBuf,
    /// Resolved path to the on-disk database (or `:memory:`). Exposed via [`Self::database_path`]
    /// so the screen can open a second connection for its recall.
    database_path: PathBuf,
    /// Set only for an in-memory database, whose lock dir is a fresh temp directory nothing else
    /// would ever clean up. Held behind an `Arc` so the removal happens when the *last* clone of
    /// this store drops, not the first: `Store` is cloned into sub-agents and tool
    /// builders, and any of those may still be locking sessions.
    _ephemeral_lock_dir: Option<Arc<EphemeralLockDir>>,
    /// What this handle's scheduler has learned about the schedules in this database. Here rather
    /// than on the scheduler because the readers that explain a held schedule, and the delete that
    /// has to forget one, hold the store and not the scheduler.
    scheduler_memory: Arc<meka_base::schedule::SchedulerMemory>,
    /// The rows this build could not read and has said so about. Shared by every clone, since a
    /// resume's hydration and the screen's page read meet the same rows.
    warned_rows: Arc<sessions::WarnedRows>,
    /// Each session's rewound stretches as last computed, under the shape of its log they were
    /// computed from; see [`sessions::RewoundCache`]. Shared by every clone, since every reader of
    /// a session's history needs them and computing them decodes the whole log.
    rewound_cache: Arc<sessions::RewoundCache>,
    /// Serializes the forks that probe their source within this process, so two concurrent forks
    /// of one dormant session do not refuse each other. `flock` cannot tell a sibling fork
    /// mid-copy from another process mid-turn, and the two deserve opposite answers: a copy is
    /// one short transaction to wait behind, a turn is not.
    probed_forks: Arc<tokio::sync::Mutex<()>>,
    /// This process's shared hold on the store, taken once the schema is current and kept while
    /// any clone lives; see [`STORE_IN_USE_STEM`].
    in_use: Arc<std::sync::OnceLock<std::fs::File>>,
}

/// File stem of the lock every process holds shared for as long as it has the store open. A
/// migration takes it exclusive, under the schema lock, and refuses when it cannot: an older
/// process still running on the store would go on writing the shape the migration replaced, and
/// the next build to read those rows would drop them.
const STORE_IN_USE_STEM: &str = "store";

/// How long to keep trying to convert a rollback-journal database to WAL before giving up.
///
/// A deadline rather than an attempt count, because the two failure modes it spans cost wildly
/// different amounts of time. When SQLite skips the busy handler for this pragma an attempt returns
/// at once, and what is wanted is many of them across the contention window; when it consults the
/// handler an attempt blocks for the full `busy_timeout` first, and ten of those would turn a
/// five-second startup failure into a fifty-second one. Counting time bounds both.
///
/// Only a first run on a fresh install can need any of this: once the database is in WAL mode the
/// pragma takes no exclusive lock and cannot contend.
const WAL_CONVERSION_DEADLINE: std::time::Duration = std::time::Duration::from_secs(5);

/// Pause between those attempts. Blocking rather than async because the whole pragma batch runs on
/// the connection's own thread, where a sleep costs nothing else.
const WAL_CONVERSION_RETRY_DELAY: std::time::Duration = std::time::Duration::from_millis(50);

impl Store {
    /// Open the store, bringing its schema forward if it is behind.
    ///
    /// `context` carries the facts a migration cannot work out for itself; see
    /// [`migrations::Context`]. It is a parameter rather than something read here because this
    /// function must not know what a profile is: the ledger is the only place allowed to
    /// act on an older Meka's store, and config is the only place that knows which profile is the
    /// default. A caller with nothing to carry forward passes the default, which every test does
    /// because a store it just created has no sessions to carry.
    ///
    /// `clock` is what the store and every handle it builds read as now.
    pub async fn open(path: &Path, context: &migrations::Context, clock: Clock) -> Result<Self> {
        let database_path = path.to_path_buf();

        // In-memory SQLite databases (a login's staging store, and tests) have no on-disk parent;
        // give each `open()` call its own ephemeral lock dir under the system temp directory so two
        // of them never share lock files.
        let is_in_memory = database_path == Path::new(":memory:");
        let lock_dir = if is_in_memory {
            std::env::temp_dir().join(format!("meka-test-locks-{}", Uuid::new_v4()))
        } else {
            if let Some(parent) = database_path.parent() {
                create_private_dir(parent)?;
                // Pre-existing parents inherit their old mode; tighten if so.
                restrict_permissions(parent, 0o700);
            }
            database_path
                .parent()
                .unwrap_or_else(|| Path::new("."))
                .join("locks")
        };
        create_private_dir(&lock_dir)?;
        restrict_permissions(&lock_dir, 0o700);
        // Owned from the moment it exists, not from the moment the store is built. Five fallible
        // steps sit between the two (opening the connection, the pragmas, the schema lock), and a
        // return from any of them must not leave the directory created with nothing holding it.
        let ephemeral_lock_dir = is_in_memory.then(|| Arc::new(EphemeralLockDir(lock_dir.clone())));

        // Pre-touched at 0600 so SQLite's `Connection::open` reuses an already-restricted file
        // rather than creating one at umask defaults to be tightened afterwards, which leaves a
        // window where another local user could open it. `-wal`/`-shm` companions still inherit
        // the umask, but the parent directory's 0700 mode keeps them inaccessible to other users.
        #[cfg(unix)]
        if !is_in_memory {
            use std::os::unix::fs::OpenOptionsExt;
            std::fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .mode(0o600)
                .open(&database_path)
                .map_err(|error| {
                    MekaError::Database(format!(
                        "failed to pre-touch the store at '{}': {}",
                        database_path.display(),
                        error
                    ))
                })?;
        }

        #[cfg(any(test, feature = "testing"))]
        let opened = if clock.follows_tokio() {
            Connection::open_waiting_as_work(&database_path).await
        } else {
            Connection::open(&database_path).await
        };
        #[cfg(not(any(test, feature = "testing")))]
        let opened = Connection::open(&database_path).await;
        let connection = opened.map_err(|error| {
            MekaError::Database(format!(
                "failed to open the store at '{}': {}",
                database_path.display(),
                error
            ))
        })?;

        // A file that pre-existed at a more permissive mode (manual setup, restored backup) is
        // tightened now; the pre-touch above is the primary protection for a new one.
        if !is_in_memory {
            restrict_permissions(&database_path, 0o600);
        }

        // SQLite defaults foreign-key enforcement to OFF per-connection; the `FOREIGN KEY` clauses
        // in `CREATE TABLE` are decorative without this. Set before `initialize_schema` so every
        // statement it runs, and every one after, sees enforcement active. Must run outside any
        // transaction to take effect.
        connection
            .call(|connection| -> rusqlite::Result<_> {
                // Restated rather than established: `rusqlite::Connection::open` already installs a
                // five-second busy timeout before any of this runs, so this pragma pins the value
                // Meka wants against a future change in that default rather than supplying one.
                // Ordered before the WAL conversion below because that is where it would matter if
                // it were ever the only source.
                connection.execute_batch(
                    "PRAGMA busy_timeout = 5000;\n\
                     PRAGMA foreign_keys = ON;",
                )?;
                // Every transaction takes the write lock at `BEGIN`, where the busy timeout
                // applies. A deferred one that has read does not wait for the lock when it comes to
                // write: SQLite answers `SQLITE_BUSY` at once. And SQLite can read inside a
                // transaction before its first write (FTS5 reads its configuration the first time a
                // connection meets the table). A transaction that only reads asks for `Deferred`,
                // or it would wait on another process's writer for nothing.
                connection.set_transaction_behavior(rusqlite::TransactionBehavior::Immediate);
                // The retry is the part that fixes something. Converting a rollback-journal
                // database to WAL takes an exclusive lock, and SQLite does not always route *that*
                // pragma's acquisition through the busy handler, so with a handler installed and
                // waiting the conversion can still return `database is locked` outright when
                // several Meka processes start together. An already-WAL database takes no
                // exclusive lock here and never contends, so this only ever bites a first run on a
                // fresh install (a systemd unit and a shell coming up together, which is the
                // ordinary case).
                //
                // WAL is what lets the screen's history connection read without blocking the
                // agent's writes, so a database left in rollback mode is a live
                // contention problem rather than a cosmetic one: worth several
                // attempts before giving up. (On `:memory:` the request is silently
                // ignored and the first attempt always succeeds.)
                let giving_up_at = std::time::Instant::now() + WAL_CONVERSION_DEADLINE;
                loop {
                    match connection.execute_batch("PRAGMA journal_mode = WAL;") {
                        Ok(()) => break,
                        Err(error) if std::time::Instant::now() >= giving_up_at => {
                            return Err(error);
                        }
                        Err(_) => std::thread::sleep(WAL_CONVERSION_RETRY_DELAY),
                    }
                }
                Ok(())
            })
            .await
            .map_err(|error| {
                MekaError::Database(format!("failed to set connection pragmas: {error}"))
            })?;

        let store = Self {
            connection: Arc::new(connection),
            clock,
            _ephemeral_lock_dir: ephemeral_lock_dir,
            probed_forks: Arc::default(),
            lock_dir,
            database_path,
            scheduler_memory: Arc::default(),
            warned_rows: Arc::default(),
            rewound_cache: Arc::default(),
            in_use: Arc::default(),
        };
        store.initialize_schema(context).await?;
        store.prune_orphan_lock_files().await;
        Ok(store)
    }

    /// Resolved path to the on-disk database (or `:memory:`). The screen opens a second synchronous
    /// connection here for its recall (see [`crate::recall::RecallStore`]).
    pub fn database_path(&self) -> &Path {
        &self.database_path
    }

    /// What this store reads as now, for a caller whose decision is compared with the store's
    /// stamps and due times.
    pub fn clock(&self) -> &Clock {
        &self.clock
    }

    async fn initialize_schema(&self, context: &migrations::Context) -> Result<()> {
        // Serialize schema work across processes.
        //
        // Two things below need it, and neither is safe on its own. The migration run decides what
        // to do by reading the store and then acts on that answer, so two processes that both read
        // "needs migrating" would both try. And `store::memory::reconcile_index` makes the
        // `sqlite_master` read that decides whether the FTS triggers have drifted *outside* the
        // transaction that replaces them; the replacement itself is one immediate transaction, so
        // no process ever sees a half-applied trigger set, but a second process can see a snapshot
        // the winner is about to invalidate and then act on it after it has stopped being true. A
        // systemd unit and an interactive session starting together is exactly when that happens.
        //
        // An OS file lock rather than a SQLite transaction, the same primitive `FileLock` uses,
        // held for the whole of the schema work so the check and the write it authorizes cannot be
        // split. The loser waits, then re-runs against the winner's finished schema and no-ops.
        let lock_path = self.lock_dir.join(format!("{SCHEMA_LOCK_STEM}.lock"));
        let schema_lock_file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&lock_path)
            .map_err(|error| {
                MekaError::Database(format!(
                    "failed to open schema lock '{}': {}",
                    lock_path.display(),
                    error
                ))
            })?;
        // Released where `schema_lock_file` closes, at the end of this function. Taken on a
        // blocking thread: `lock()` waits for however long another process holds it, and a runtime
        // worker parked on it is one every other task on this runtime loses for the duration.
        let _schema_lock_file = tokio::task::spawn_blocking({
            let lock_path = lock_path.clone();
            move || {
                schema_lock_file.lock().map_err(|error| {
                    MekaError::Database(format!(
                        "failed to acquire schema lock '{}': {}",
                        lock_path.display(),
                        error
                    ))
                })?;
                Ok::<_, MekaError>(schema_lock_file)
            }
        })
        .await
        .map_err(|error| {
            MekaError::Database(format!("the schema lock task did not complete: {error}"))
        })??;

        // Migrations, not declaration. [`migrations::plan`] decides what this store needs and
        // [`migrations::apply`] performs it, both under the lock taken above, so two processes
        // starting together cannot each decide to migrate and then both try. Everything downstream
        // of this point may assume the current schema unconditionally, which is the whole benefit;
        // [`migrations`] states the rule that keeps it true.
        //
        // What the lock costs, and it is real: opening the store takes a write lock even when there
        // is nothing to do, so a long-running writer elsewhere fails commands that only read. An
        // external `BEGIN IMMEDIATE` held for eight seconds kills `meka --oneshot` at 5.1 seconds
        // with `failed to initialize schema in '<path>': database is locked`, and
        // `meka session list` (a pure read) dies the same way. A rare, loud, retryable startup
        // error is the accepted half of that trade.
        let in_use_path = self.lock_dir.join(format!("{STORE_IN_USE_STEM}.lock"));
        let in_use = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&in_use_path)
            .map_err(|error| {
                MekaError::Database(format!(
                    "failed to open the store's in-use lock '{}': {}",
                    in_use_path.display(),
                    error
                ))
            })?;

        let database_path = self.database_path.clone();
        let context = context.clone();
        let (plan, backup, in_use) = self
            .connection
            .call(move |connection| -> std::result::Result<_, MekaError> {
                let plan = migrations::plan(connection)?;
                // Carrying an existing store forward, and only then: a process still running on it
                // holds the in-use lock shared, and would keep writing what this replaces.
                let migrating = plan.from > 0 && plan.migrates();
                if migrating {
                    match in_use.try_lock() {
                        Ok(()) => {}
                        Err(std::fs::TryLockError::WouldBlock) => {
                            return Err(MekaError::Database(
                                "another Meka process is using the store; stop it, then run \
                                 this again to upgrade the store"
                                    .to_string(),
                            ));
                        }
                        Err(std::fs::TryLockError::Error(error)) => {
                            return Err(MekaError::Database(format!(
                                "failed to take the store's in-use lock: {error}"
                            )));
                        }
                    }
                }
                // Before anything is written, and only when there is something to lose. `from > 0`
                // is what distinguishes carrying an existing store forward from building a new one:
                // a fresh store has no data to preserve, and copying the empty file it does not yet
                // have would leave a `.v0.bak` beside every first run. The copy carries its own
                // `user_version`, so restoring it yields a store that migrates once when next
                // opened rather than one mistaken for already-current.
                let backup = if plan.from > 0 && plan.migrates() {
                    back_up_before_migrating(connection, &database_path, plan.from)?
                } else {
                    None
                };
                if let Err(failure) = migrations::apply(connection, plan, &context) {
                    if let Some(copy) = &backup {
                        settle_copy_of_failed_migration(&failure, copy);
                    }
                    return Err(failure.into());
                }
                // After `apply`, never before. Two orderings have to hold at once and only this one
                // gives both: a copy must exist before an older one is removed, which the `?` on
                // `back_up_before_migrating` above guarantees, *and* the older copy must survive a
                // migration that fails. `apply` rolls its own transaction back and reports "The
                // store is unchanged", but deleting a file is not part of that transaction, so
                // pruning first would have a failed upgrade destroy the copy the user is told to
                // fall back on, and every retry take another one. Once `apply` has returned `Ok`,
                // the copies below it are genuinely superseded. See `prune_older_backups`.
                if let Some(target) = &backup {
                    prune_older_backups(&database_path, target);
                }
                // Reconciliation rather than creation, and outside the ledger for that reason: it
                // asks whether this database's FTS triggers are the ones this build requires and
                // makes them so, which is as true of a store created a minute ago as of one carried
                // forward. `crate::memory` owns the reasoning.
                crate::memory::reconcile_index(connection).map_err(|error| {
                    MekaError::Database(format!("failed to reconcile the memory index: {error}"))
                })?;
                // The session search index, for the same reason, and after the ledger for one
                // more: its first fill is this pass, since the step that created it may not read
                // a row the way Meka does.
                crate::search::reconcile_index(connection).map_err(|error| {
                    MekaError::Database(format!(
                        "failed to reconcile the session search index: {error}"
                    ))
                })?;
                // Held shared from here on, under the schema lock still, so no migration can come
                // between this process reading the current schema and saying it is on it. An
                // exclusive holder exists only under the schema lock, so this does not wait.
                if migrating && let Err(error) = in_use.unlock() {
                    tracing::warn!("failed to release the store's in-use lock: {error}");
                }
                if let Err(error) = in_use.try_lock_shared() {
                    tracing::warn!("failed to hold the store's in-use lock: {error}");
                }
                Ok((plan, backup, in_use))
            })
            .await
            .map_err(|error| match error {
                connection::Error::Error(inner) => inner,
                closed @ connection::Error::ConnectionClosed => MekaError::Database(format!(
                    "failed to initialize schema in '{}': {}",
                    self.database_path.display(),
                    closed
                )),
            })?;

        if self.in_use.set(in_use).is_err() {
            tracing::debug!("the store's in-use lock was already held by this handle");
        }

        if plan.migrates() {
            match backup {
                Some(path) => tracing::info!(
                    "brought the store forward from schema version {from} to {head}; the pre-migration copy is at {path}",
                    from = plan.from,
                    head = plan.head,
                    path = path.display()
                ),
                None => tracing::info!(
                    "brought the store forward from schema version {from} to {head}",
                    from = plan.from,
                    head = plan.head
                ),
            }
        } else if plan.classified {
            tracing::info!(
                "stamped schema version {head} on a store that carried none",
                head = plan.head
            );
        }
        Ok(())
    }

    /// Close the store once every call handed over before this has run, and answer once its
    /// connection is closed: what a process that ends waits for, so no write it made is lost with
    /// it. Every call after, on any clone, is refused as the connection being closed.
    pub async fn close(&self) {
        self.connection.close().await;
    }

    /// Run `PRAGMA wal_checkpoint(TRUNCATE)` to flush the SQLite write-ahead log into the main
    /// database file. Called from `meka serve`'s graceful-shutdown path so a `SIGTERM` followed
    /// by a fresh `meka` process invocation doesn't see a long WAL replay on open. A failure is
    /// not fatal to the caller: SQLite recovers from an unflushed WAL on next open.
    pub async fn checkpoint(&self) -> Result<()> {
        self.connection
            .call(|connection| -> rusqlite::Result<_> {
                connection.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;
                Ok(())
            })
            .await
            .map_err(|error| MekaError::Database(format!("failed to checkpoint the WAL: {error}")))
    }
}

impl Store {
    /// The credential tables, on this store's connection.
    pub fn token_store(&self) -> TokenStore {
        TokenStore {
            connection: Arc::clone(&self.connection),
            clock: self.clock.clone(),
            lock_dir: self.lock_dir.clone(),
            _ephemeral_lock_dir: self._ephemeral_lock_dir.clone(),
        }
    }

    /// The schedules table, on this store's connection.
    pub fn schedule_store(&self) -> crate::schedule::ScheduleStore {
        crate::schedule::ScheduleStore::new(
            Arc::clone(&self.connection),
            Arc::clone(&self.scheduler_memory),
            self.clock.clone(),
        )
    }

    /// What this handle's scheduler has learned about the schedules in this database.
    pub fn scheduler_memory(&self) -> &meka_base::schedule::SchedulerMemory {
        &self.scheduler_memory
    }

    /// Handle on the memory store. See [`crate::memory`] for why it shares this database
    /// rather than owning one: Meka has one database, and a second would be a new thing to back
    /// up, lock and explain for the sake of two tables.
    pub fn memory_store(
        &self,
        enabled: bool,
        inline_max_bytes: usize,
    ) -> Arc<crate::memory::MemoryStore> {
        crate::memory::MemoryStore::new(
            Arc::clone(&self.connection),
            enabled,
            inline_max_bytes,
            self.clock.clone(),
        )
    }

    /// The background-tasks table, on this store's connection.
    pub fn background_store(&self) -> crate::background::BackgroundStore {
        crate::background::BackgroundStore::new(Arc::clone(&self.connection), self.clock.clone())
    }

    /// The turns table, on this store's connection.
    pub fn turn_store(&self) -> crate::turns::TurnStore {
        crate::turns::TurnStore::new(Arc::clone(&self.connection), self.clock.clone())
    }

    /// The inbox table, on this store's connection.
    pub fn inbox_store(&self) -> crate::inbox::InboxStore {
        crate::inbox::InboxStore::new(Arc::clone(&self.connection), self.clock.clone())
    }
}

impl Store {
    /// A store in memory alone, through the same ledger as one on disk: a login's staging store,
    /// which holds what the flow mints until the door that commits it, and every test's.
    pub async fn in_memory(clock: Clock) -> Result<Self> {
        Self::open(Path::new(":memory:"), &Default::default(), clock).await
    }
}

#[cfg(any(test, feature = "testing"))]
impl Store {
    /// An in-memory store at the current schema.
    ///
    /// `:memory:`, spelled out. `None` is not "no path" but *the default path*, so a helper that
    /// passed it would create sessions in the developer's own `meka.db` on every `cargo test`, and
    /// migrate and back it up on the way in.
    pub async fn for_test() -> Self {
        Self::with_clock_for_test(Clock::system()).await
    }

    /// An in-memory store at the current schema that reads `clock` as now.
    #[allow(
        clippy::expect_used,
        reason = "a test fixture panics on failure by design"
    )]
    pub async fn with_clock_for_test(clock: Clock) -> Self {
        Self::in_memory(clock)
            .await
            .expect("an in-memory store opens")
    }
}

/// Helpers the store's session tests share with the tests of the layers above.
#[cfg(any(test, feature = "testing"))]
pub mod testing {
    use super::*;

    #[allow(
        clippy::expect_used,
        reason = "a test fixture panics on failure by design"
    )]
    pub async fn plain_session(store: &Store, words: &str) -> Uuid {
        let id = store
            .create_session(None, "test-profile".to_string())
            .await
            .expect("create");
        store
            .save_event(
                id,
                &meka_base::conversation::Event::Append(meka_base::conversation::Message::user(
                    words,
                )),
                None,
            )
            .await
            .expect("seed");
        id
    }
}

#[cfg(test)]
mod tests;
