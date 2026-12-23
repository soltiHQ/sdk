//! Isolated Prometheus registry for one Solti observer.
//! Only terminal result classes are labels. Observer gaps restore the
//! gauge, while durations and counters cover observed changes.
use prometheus::{Histogram, HistogramOpts, IntCounter, IntCounterVec, IntGauge, Opts, Registry};

use solti_observe::{Observer, Sample, label};

/// Prometheus collector set with its own registry and no global registration.
#[derive(Clone, Debug)]
pub struct Prometheus {
    registry: Registry,
    active: IntGauge,
    attempts: Histogram,
    finished: IntCounterVec,
    gaps: IntCounter,
}

impl Prometheus {
    /// Creates the four metric families in an isolated registry.
    ///
    /// # Errors
    /// Returns an error if descriptor construction or registration fails.
    pub fn new() -> Result<Self, prometheus::Error> {
        let registry = Registry::new();
        let active = IntGauge::new(
            "solti_active_submissions",
            "Live submissions including reservations",
        )?;
        let attempts = Histogram::with_opts(HistogramOpts::new(
            "solti_attempt_seconds",
            "Time to an attempt decision",
        ))?;
        let finished = IntCounterVec::new(
            Opts::new("solti_finished_total", "Observed terminal submissions"),
            &["result"],
        )?;
        let gaps = IntCounter::new("solti_observer_resyncs_total", "Resyncs after observer lag")?;
        registry.register(Box::new(active.clone()))?;
        registry.register(Box::new(attempts.clone()))?;
        registry.register(Box::new(finished.clone()))?;
        registry.register(Box::new(gaps.clone()))?;
        Ok(Self {
            registry,
            active,
            attempts,
            finished,
            gaps,
        })
    }

    /// Access for gathering or registering additional application metrics.
    pub fn registry(&self) -> &Registry {
        &self.registry
    }

    /// Encodes this registry in Prometheus text format.
    ///
    /// # Errors
    /// Returns encoding errors from the exporter.
    pub fn encode(&self) -> Result<String, prometheus::Error> {
        prometheus::TextEncoder::new().encode_to_string(&self.registry.gather())
    }
}

impl Observer for Prometheus {
    fn record(&self, sample: Sample) {
        match sample {
            Sample::Active(count) => self.active.set(count.try_into().unwrap_or(i64::MAX)),
            Sample::Attempt { elapsed, .. } => self.attempts.observe(elapsed.as_secs_f64()),
            Sample::Finished(kind) => self.finished.with_label_values(&[label(kind)]).inc(),
            Sample::Gap => self.gaps.inc(),
            _ => {}
        }
    }
}
