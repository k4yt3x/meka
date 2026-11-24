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
mod tests {
    use super::*;

    fn start() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2030-01-01T00:00:00Z")
            .expect("a fixed instant")
            .with_timezone(&Utc)
    }

    /// The clock stands still while tokio's paused clock does, and moves by exactly what it moves.
    #[tokio::test(start_paused = true)]
    async fn a_clock_following_tokio_moves_only_when_tokio_s_clock_does() {
        let clock = Clock::following_tokio_for_test(start());
        assert_eq!(clock.now(), start());
        tokio::task::yield_now().await;
        assert_eq!(clock.now(), start(), "nothing moved the paused clock");
        tokio::time::advance(std::time::Duration::from_secs(90)).await;
        assert_eq!(clock.now(), start() + chrono::Duration::seconds(90));
        tokio::time::sleep(std::time::Duration::from_secs(10)).await;
        assert_eq!(
            clock.now(),
            start() + chrono::Duration::seconds(100),
            "a sleep auto-advances it by the sleep, and no more"
        );
    }

    /// Read from a thread outside the runtime, as a store call's closure would, the clock still
    /// answers the runtime's paused time and not the time the thread sees.
    #[tokio::test(start_paused = true)]
    async fn a_clock_following_tokio_reads_the_runtime_s_time_from_another_thread() {
        let clock = Clock::following_tokio_for_test(start());
        tokio::time::advance(std::time::Duration::from_secs(3600)).await;
        let elsewhere = std::thread::spawn({
            let clock = clock.clone();
            move || clock.now()
        })
        .join()
        .expect("the thread reads the clock");
        assert_eq!(elsewhere, start() + chrono::Duration::hours(1));
    }
}
