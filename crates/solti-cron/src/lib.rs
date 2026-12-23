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
pub struct Cron(croner::Cron);

impl FromStr for Cron {
    type Err = Error;

    fn from_str(pattern: &str) -> Result<Self, Self::Err> {
        pattern.parse().map(Self)
    }
}

impl Cron {
    /// Finds the first matching instant strictly after `time`.
    ///
    /// # Errors
    /// Fails if there is no further occurrence in the supported calendar.
    pub fn next_after(&self, time: Timestamp) -> Result<Timestamp, Error> {
        self.0
            .find_next_occurrence(&time.to_zoned(jiff::tz::TimeZone::UTC), false)
            .map(|t| t.timestamp())
    }

    /// Waits for the next scheduled instant and returns its planned time.
    /// Cancel-safe. Rechecks the wall clock at least once a minute so that
    /// clock adjustments cannot trigger an early run or a long stale sleep.
    ///
    /// # Errors
    /// Returns the same calendar errors as [`Self::next_after`].
    pub async fn tick(&self) -> Result<Timestamp, Error> {
        let next = self.next_after(Timestamp::now())?;
        while let Ok(wait) = Duration::try_from(next - Timestamp::now()) {
            tokio::time::sleep(wait.min(Duration::from_secs(60))).await;
        }
        Ok(next)
    }
}
