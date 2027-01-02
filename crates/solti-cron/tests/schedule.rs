//! Calendar edge cases and cancellation of waiting.
use solti_cron::{Cron, Timestamp};
use std::time::Duration;

#[test]
fn leap_day_strictly_after_and_invalid_pattern() {
    let schedule: Cron = "0 12 29 2 *".parse().unwrap();
    let now: Timestamp = "2024-02-29T12:00:00Z".parse().unwrap();
    assert_eq!(
        schedule.next_after(now).unwrap(),
        "2028-02-29T12:00:00Z".parse::<Timestamp>().unwrap()
    );
    assert!("61 * * * *".parse::<Cron>().is_err());
}

#[tokio::test(start_paused = true)]
async fn waiting_is_cancellable() {
    let mut schedule: Cron = "0 0 1 1 *".parse().unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(1), schedule.tick())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn tick_returns_the_planned_utc_second() {
    let mut schedule: Cron = "* * * * * *".parse().unwrap();
    let before = Timestamp::now();
    let tick = schedule.tick().await.unwrap();
    assert!(before < tick && tick <= Timestamp::now());
    assert_eq!(tick.subsec_nanosecond(), 0);
}
