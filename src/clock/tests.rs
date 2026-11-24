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
