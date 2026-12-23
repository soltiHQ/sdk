//! Explicit subscriber configuration and structured supervisor events.
//! The application chooses between a scoped dispatcher and global installation.

use solti_observe::{Observer, Sample, label};
use std::{error::Error, fmt};
use tracing::{Dispatch, Level};
use tracing_subscriber::{filter::LevelFilter, layer::SubscriberExt};

/// Errors from creating an output or installing the subscriber.
pub type LoggerError = Box<dyn Error + Send + Sync>;

#[derive(Debug, Clone)]
enum Format {
    Text,
    #[cfg(feature = "json")]
    Json,
    #[cfg(feature = "journald")]
    Journal(Option<String>),
}

/// Subscriber configuration with a default INFO threshold.
#[must_use]
#[derive(Clone, Debug)]
pub struct Logger {
    format: Format,
    level: Level,
}

impl Logger {
    /// Human-readable events on standard error.
    pub fn text() -> Self {
        Self {
            format: Format::Text,
            level: Level::INFO,
        }
    }

    /// Newline-delimited JSON events on standard error.
    #[cfg(feature = "json")]
    pub fn json() -> Self {
        Self {
            format: Format::Json,
            ..Self::text()
        }
    }

    /// Events in the system journal. Opening the socket happens at build time.
    #[cfg(feature = "journald")]
    pub fn journald() -> Self {
        Self {
            format: Format::Journal(Some("F".into())),
            ..Self::text()
        }
    }

    /// Configures journald's field prefix. Use `None` for native field names.
    #[cfg(feature = "journald")]
    pub fn with_field_prefix(mut self, prefix: Option<String>) -> Self {
        if let Format::Journal(p) = &mut self.format {
            *p = prefix;
        }
        self
    }

    /// Chooses the most verbose level to publish.
    pub fn level(mut self, level: Level) -> Self {
        self.level = level;
        self
    }

    /// Builds a scoped dispatcher without modifying the process default.
    ///
    /// # Errors
    /// Returns an error if the configured destination cannot be opened.
    pub fn build(self) -> Result<Dispatch, LoggerError> {
        let filter = LevelFilter::from_level(self.level);
        let registry = tracing_subscriber::registry().with(filter);
        let layer = tracing_subscriber::fmt::layer().with_writer(std::io::stderr);
        Ok(match self.format {
            Format::Text => Dispatch::new(registry.with(layer)),
            #[cfg(feature = "json")]
            Format::Json => Dispatch::new(registry.with(layer.json())),
            #[cfg(feature = "journald")]
            Format::Journal(prefix) => {
                Dispatch::new(registry.with(tracing_journald::layer()?.with_field_prefix(prefix)))
            }
        })
    }

    /// Installs this dispatcher globally. Call once from the executable.
    ///
    /// # Errors
    /// Fails on an inaccessible destination or an existing global subscriber.
    pub fn install(self) -> Result<(), LoggerError> {
        tracing::dispatcher::set_global_default(self.build()?)?;
        Ok(())
    }
}

/// Payload-free lifecycle events for an application-chosen subscriber.
#[derive(Clone, Copy, Default)]
pub struct Events;

impl fmt::Debug for Events {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Events")
    }
}

impl Observer for Events {
    fn record(&self, sample: Sample) {
        match sample {
            Sample::Active(active) => tracing::debug!(active, "active submissions"),
            Sample::Gap => tracing::warn!("observer lagged, resynchronizing"),
            Sample::Finished(kind) => tracing::info!(outcome = label(kind), "execution finished"),
            Sample::Attempt { elapsed, result } => tracing::debug!(
                elapsed_seconds = elapsed.as_secs_f64(),
                ?result,
                "attempt finished"
            ),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn building_multiple_scoped_dispatchers_is_supported() {
        let quiet = Logger::text().level(Level::ERROR).build().unwrap();
        let another = Logger::text().build().unwrap();
        tracing::dispatcher::with_default(&quiet, || {
            assert!(!tracing::enabled!(Level::INFO));
            Events.record(Sample::Gap);
        });
        tracing::dispatcher::with_default(&another, || assert!(tracing::enabled!(Level::INFO)));
    }
}
