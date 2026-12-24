//! UTC cron triggers for a caller-owned loop. A trigger never spawns work.
//! Waiting again schedules the next future occurrence, skipping missed runs.
//! Use `tokio::select!` or `Context::run_until_cancelled` to stop waiting.
//!
//! ```
//! use solti_cron::{Cron, Timestamp};
//! let schedule: Cron = "0 4 * * *".parse()?;
//! let now = Timestamp::now();
//! assert!(schedule.next_after(now)? > now);
//! # Ok::<_, solti_cron::Error>(())
//! ```

pub use croner::errors::CronError as Error;
pub use jiff::Timestamp;
use std::{str::FromStr, time::Duration};

/// Parsed cron expression, with optional seconds and year. All dates use UTC.
#[derive(Debug, Clone)]
pub struct Cron {
    schedule: croner::Cron,
    last: Option<Timestamp>,
}

impl FromStr for Cron {
    type Err = Error;

    fn from_str(pattern: &str) -> Result<Self, Self::Err> {
        Ok(Self {
            schedule: pattern.parse()?,
            last: None,
        })
    }
}

impl Cron {
    /// Finds the first matching instant strictly after `time`, ignoring tick history.
    ///
    /// # Errors
    /// Fails if there is no further occurrence in the supported calendar.
    pub fn next_after(&self, time: Timestamp) -> Result<Timestamp, Error> {
        self.schedule
            .find_next_occurrence(&time.to_zoned(jiff::tz::TimeZone::UTC), false)
            .map(|t| t.timestamp())
    }

    fn next_tick(&self, now: Timestamp) -> Result<Timestamp, Error> {
        self.next_after(self.last.map_or(now, |last| now.max(last)))
    }

    /// Waits for the next occurrence and returns its scheduled UTC time.
    ///
    /// Each call selects the first occurrence strictly after both the current
    /// time and the last tick this instance returned. A backward clock change
    /// can extend the wait. If the clock jumps past the selected occurrence,
    /// this call still returns its planned time. The next call skips missed runs.
    /// The wait uses sleep intervals of at most 60 seconds to recheck the clock.
    ///
    /// Cancelling the wait leaves the last tick unchanged. A clone inherits
    /// that history and then advances independently. Parsing starts fresh.
    ///
    /// # Errors
    /// Returns the same calendar errors as [`Self::next_after`].
    pub async fn tick(&mut self) -> Result<Timestamp, Error> {
        let next = self.next_tick(Timestamp::now())?;
        while let Ok(wait) = Duration::try_from(next - Timestamp::now()) {
            tokio::time::sleep(wait.min(Duration::from_secs(60))).await;
        }
        self.last = Some(next);
        Ok(next)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn next_tick_skips_repeated_and_missed_occurrences() {
        let mut schedule: Cron = "0 12 * * *".parse().unwrap();
        let time = |s: &str| s.parse::<Timestamp>().unwrap();
        let before = time("2026-12-01T11:59:59Z");
        let first = schedule.next_tick(before).unwrap();
        assert_eq!(first, time("2026-12-01T12:00:00Z"));
        schedule.last = Some(first);
        assert_eq!(
            schedule.next_tick(before).unwrap(),
            time("2026-12-02T12:00:00Z")
        );
        assert_eq!(
            schedule.next_tick(time("2026-12-03T13:00:00Z")).unwrap(),
            time("2026-12-04T12:00:00Z")
        );
        assert_eq!(schedule.next_after(before).unwrap(), first);
    }
}
