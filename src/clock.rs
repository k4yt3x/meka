//! The current time, read through one value a host makes and hands down rather than asked of the
//! system wherever it is needed.
//!
//! Every host runs on [`Clock::system`]. A test can hand the store a clock that follows tokio's
//! own, so pausing and advancing tokio's clock moves timestamps, due times and timers together,
//! with no sleep.

use chrono::{DateTime, Utc};

/// Where the current time comes from. Cheap to clone; every clone reads the same time.
#[derive(Clone, Debug)]
pub(crate) struct Clock {
    source: Source,
}

#[derive(Clone, Debug)]
enum Source {
    System,
    #[cfg(test)]
    FollowingTokio {
        start: DateTime<Utc>,
        origin: tokio::time::Instant,
        /// Entered for every reading: on a thread outside the runtime, the store's own among them,
        /// `tokio::time::Instant::now` reads the system's monotonic clock rather than the
        /// runtime's paused one.
        runtime: tokio::runtime::Handle,
    },
}

impl Clock {
    /// The system's clock.
    pub(crate) const fn system() -> Self {
        Self {
            source: Source::System,
        }
    }

    /// A clock that reads `start` when made and moves exactly as the current runtime's tokio clock
    /// does: under `start_paused` it stands still until the test advances tokio's clock or a sleep
    /// auto-advances it. Made inside a runtime; it reads that runtime's clock from any thread.
    #[cfg(test)]
    pub(crate) fn following_tokio_for_test(start: DateTime<Utc>) -> Self {
        Self {
            source: Source::FollowingTokio {
                start,
                origin: tokio::time::Instant::now(),
                runtime: tokio::runtime::Handle::current(),
            },
        }
    }

    /// Whether this clock follows tokio's, whose paused clock jumps to its next timer whenever the
    /// runtime has nothing to run.
    #[cfg(test)]
    pub(crate) const fn follows_tokio(&self) -> bool {
        matches!(self.source, Source::FollowingTokio { .. })
    }

    /// The current time.
    pub(crate) fn now(&self) -> DateTime<Utc> {
        match &self.source {
            // Not `Utc::now()`, which panics on a system clock set before 1970.
            Source::System => DateTime::<Utc>::from(std::time::SystemTime::now()),
            #[cfg(test)]
            Source::FollowingTokio {
                start,
                origin,
                runtime,
            } => {
                let elapsed = {
                    let _entered = runtime.enter();
                    origin.elapsed()
                };
                chrono::Duration::from_std(elapsed)
                    .ok()
                    .and_then(|elapsed| start.checked_add_signed(elapsed))
                    .unwrap_or(DateTime::<Utc>::MAX_UTC)
            }
        }
    }
}

#[cfg(test)]
mod tests;
