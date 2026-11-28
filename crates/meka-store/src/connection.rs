//! The store's connection to its database: one SQLite connection on a thread of its own, which runs
//! the closures it is handed one at a time, in the order they were handed over. A caller awaits
//! SQLite without blocking the runtime, and no two callers interleave on the connection.

use std::{path::Path, sync::mpsc};

/// One closure the connection's thread runs against the connection.
type Job = Box<dyn FnOnce(&mut rusqlite::Connection) + Send + 'static>;

/// What the connection's thread is handed, in order.
enum Message {
    Run(Job),
    /// Close the connection, everything handed over before this having run, and say so here.
    Close(tokio::sync::oneshot::Sender<()>),
}

/// A handle to the connection's thread. Clones share the one connection; the thread, and the
/// connection with it, ends once the last handle is dropped and every job handed over has run, or
/// once it is closed.
#[derive(Clone, Debug)]
pub(crate) struct Connection {
    jobs: mpsc::Sender<Message>,
    /// Whether a caller waits for the connection's thread on a blocking task, which a paused tokio
    /// clock counts as work. A wait on the thread itself is invisible to tokio, so a paused clock
    /// would jump to its next timer during every call.
    #[cfg(any(test, feature = "testing"))]
    waits_as_work: bool,
    /// How often the inbox's two reads for an interrupt were asked, for a test that holds a
    /// process to asking neither while it has no reason to.
    #[cfg(any(test, feature = "testing"))]
    pub(crate) interrupt_reads: std::sync::Arc<InterruptReads>,
}

/// The inbox's reads for an interrupt, counted: one session's, and every busy session's at once.
#[cfg(any(test, feature = "testing"))]
#[derive(Debug, Default)]
pub(crate) struct InterruptReads {
    pub(crate) one_session: std::sync::atomic::AtomicUsize,
    pub(crate) busy_sessions: std::sync::atomic::AtomicUsize,
}

/// Why a call came back without the closure's answer.
#[derive(Debug)]
pub(crate) enum Error<E = rusqlite::Error> {
    /// The connection's thread is gone, which a closure that panicked on it leaves behind.
    ConnectionClosed,
    /// The closure ran and answered with this error.
    Error(E),
}

impl<E: std::fmt::Display> std::fmt::Display for Error<E> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ConnectionClosed => formatter.write_str("the database connection is closed"),
            Self::Error(error) => error.fmt(formatter),
        }
    }
}

impl<E: std::error::Error + 'static> std::error::Error for Error<E> {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::ConnectionClosed => None,
            Self::Error(error) => Some(error),
        }
    }
}

/// Why a connection could not be opened.
#[derive(Debug)]
pub(crate) enum OpenError {
    /// The thread the connection would live on did not start, or stopped before it opened one.
    Thread(String),
    /// SQLite failed to open the database.
    Sqlite(rusqlite::Error),
}

impl std::fmt::Display for OpenError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Thread(reason) => write!(formatter, "the database thread {reason}"),
            Self::Sqlite(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for OpenError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Thread(_) => None,
            Self::Sqlite(error) => Some(error),
        }
    }
}

impl Connection {
    /// Open the database at `path` on a thread of its own.
    pub(crate) async fn open(path: impl AsRef<Path>) -> Result<Self, OpenError> {
        let path = path.as_ref().to_owned();
        Self::start(
            move || rusqlite::Connection::open(path),
            #[cfg(any(test, feature = "testing"))]
            false,
        )
        .await
    }

    /// [`Self::open`] with every wait for the connection's thread made on a blocking task, the wait
    /// for it to open included, for a store whose clock follows tokio's.
    #[cfg(any(test, feature = "testing"))]
    pub(super) async fn open_waiting_as_work(path: impl AsRef<Path>) -> Result<Self, OpenError> {
        let path = path.as_ref().to_owned();
        Self::start(move || rusqlite::Connection::open(path), true).await
    }

    /// Open a database in memory on a thread of its own.
    #[cfg(any(test, feature = "testing"))]
    pub(crate) async fn open_in_memory() -> Result<Self, OpenError> {
        Self::start(
            rusqlite::Connection::open_in_memory,
            #[cfg(any(test, feature = "testing"))]
            false,
        )
        .await
    }

    /// Start the thread, open the connection on it with `open`, and hand back the handle once it
    /// is open.
    async fn start(
        open: impl FnOnce() -> rusqlite::Result<rusqlite::Connection> + Send + 'static,
        #[cfg(any(test, feature = "testing"))] waits_as_work: bool,
    ) -> Result<Self, OpenError> {
        let (jobs, received) = mpsc::channel::<Message>();
        let (opened, opening) = tokio::sync::oneshot::channel::<rusqlite::Result<()>>();
        std::thread::Builder::new()
            .name("meka-store".to_string())
            .spawn(move || {
                let mut connection = match open() {
                    Ok(connection) => connection,
                    Err(error) => {
                        if opened.send(Err(error)).is_err() {
                            tracing::debug!("the store's opener stopped waiting for its refusal");
                        }
                        return;
                    }
                };
                if opened.send(Ok(())).is_err() {
                    tracing::debug!("the store's opener stopped waiting for its connection");
                    return;
                }
                while let Ok(message) = received.recv() {
                    match message {
                        Message::Run(job) => job(&mut connection),
                        Message::Close(closed) => {
                            drop(connection);
                            // What was handed over after the close is dropped with the channel,
                            // so each of its callers is told the connection is closed.
                            drop(received);
                            if closed.send(()).is_err() {
                                tracing::debug!("the store's closer stopped waiting for it");
                            }
                            return;
                        }
                    }
                }
            })
            .map_err(|error| OpenError::Thread(format!("did not start: {error}")))?;
        #[cfg(any(test, feature = "testing"))]
        let opening = if waits_as_work {
            tokio::task::spawn_blocking(move || opening.blocking_recv())
                .await
                .map_err(|_| OpenError::Thread("stopped before it opened".to_string()))?
        } else {
            opening.await
        };
        #[cfg(not(any(test, feature = "testing")))]
        let opening = opening.await;
        match opening {
            Ok(Ok(())) => Ok(Self {
                jobs,
                #[cfg(any(test, feature = "testing"))]
                waits_as_work,
                #[cfg(any(test, feature = "testing"))]
                interrupt_reads: std::sync::Arc::default(),
            }),
            Ok(Err(error)) => Err(OpenError::Sqlite(error)),
            Err(_) => Err(OpenError::Thread("stopped before it opened".to_string())),
        }
    }

    /// Run `function` against the connection, after every closure handed over before it, and
    /// answer with what it answered.
    pub(crate) async fn call<F, R, E>(&self, function: F) -> Result<R, Error<E>>
    where
        F: FnOnce(&mut rusqlite::Connection) -> Result<R, E> + Send + 'static,
        R: Send + 'static,
        E: Send + 'static,
    {
        let (answer, answered) = tokio::sync::oneshot::channel();
        self.jobs
            .send(Message::Run(Box::new(move |connection| {
                // A caller that stopped waiting has its closure run all the same, since a write
                // half done is worse than one done unread.
                if answer.send(function(connection)).is_err() {
                    tracing::trace!("a store call's caller stopped waiting for its answer");
                }
            })))
            .map_err(|_| Error::ConnectionClosed)?;
        #[cfg(any(test, feature = "testing"))]
        if self.waits_as_work {
            return tokio::task::spawn_blocking(move || answered.blocking_recv())
                .await
                .map_err(|_| Error::ConnectionClosed)?
                .map_err(|_| Error::ConnectionClosed)?
                .map_err(Error::Error);
        }
        answered
            .await
            .map_err(|_| Error::ConnectionClosed)?
            .map_err(Error::Error)
    }

    /// Close the connection once every closure handed over before this has run, and answer once
    /// its thread has closed it. A call made after answers [`Error::ConnectionClosed`], on every
    /// clone; a connection closed already answers at once.
    pub(crate) async fn close(&self) {
        let (closed, closing) = tokio::sync::oneshot::channel();
        if self.jobs.send(Message::Close(closed)).is_err() {
            return;
        }
        #[cfg(any(test, feature = "testing"))]
        if self.waits_as_work {
            if tokio::task::spawn_blocking(move || closing.blocking_recv())
                .await
                .is_err()
            {
                tracing::debug!("the wait for the store's thread to close ended early");
            }
            return;
        }
        if closing.await.is_err() {
            tracing::debug!("the store's thread ended before it said it had closed");
        }
    }
}

#[cfg(test)]
mod tests;
