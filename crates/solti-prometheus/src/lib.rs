//! Isolated Prometheus registry for one or more supervisors.
//! Only terminal result classes are labels. Observer gaps restore the
//! gauge, while durations and counters cover observed changes.
use std::sync::{Arc, Mutex, MutexGuard};

use prometheus::{Histogram, HistogramOpts, IntCounter, IntCounterVec, IntGauge, Opts, Registry};

use solti_observe::{FINISH_LABELS, Observer, Sample, finish_index};

/// Prometheus collector set with its own registry and no global registration.
#[derive(Clone, Debug)]
pub struct Prometheus {
    registry: Registry,
    active: IntGauge,
    // Direct clones share slot zero. None marks a vacant subscription.
    sources: Arc<Mutex<Vec<Option<usize>>>>,
    attempts: Histogram,
    finished: Arc<[IntCounter]>,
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
        let results = IntCounterVec::new(
            Opts::new("solti_finished_total", "Observed terminal submissions"),
            &["result"],
        )?;
        // Resolve each series once. Event delivery only increments its counter.
        let finished = FINISH_LABELS
            .into_iter()
            .map(|result| results.get_metric_with_label_values(&[result]))
            .collect::<Result<Arc<[_]>, _>>()?;
        let gaps = IntCounter::new("solti_observer_resyncs_total", "Resyncs after observer lag")?;
        registry.register(Box::new(active.clone()))?;
        registry.register(Box::new(attempts.clone()))?;
        registry.register(Box::new(results))?;
        registry.register(Box::new(gaps.clone()))?;
        Ok(Self {
            registry,
            active,
            sources: Arc::new(Mutex::new(vec![Some(0)])),
            attempts,
            finished,
            gaps,
        })
    }

    /// Creates an independent source for one [subscription](solti_observe::observe).
    ///
    /// Use one observer per supervisor. The active gauge sums the latest
    /// count from each observer. Dropping an observer removes only its
    /// active count. Counters and histograms retain the observed events.
    ///
    /// Direct recordings through `Prometheus` and its clones share one
    /// additional count. Dropping a clone does not reset it.
    pub fn observer(&self) -> impl Observer + Send + 'static + use<> {
        let mut sources = self.sources();
        let slot = match sources.iter().position(Option::is_none) {
            Some(slot) => {
                sources[slot] = Some(0);
                slot
            }
            None => {
                sources.push(Some(0));
                sources.len() - 1
            }
        };
        Subscription {
            metrics: self.clone(),
            slot,
        }
    }

    fn sources(&self) -> MutexGuard<'_, Vec<Option<usize>>> {
        self.sources.lock().unwrap_or_else(|err| err.into_inner())
    }

    fn set_active(&self, slot: usize, count: Option<usize>) {
        let mut sources = self.sources();
        sources[slot] = count;
        while sources.last() == Some(&None) {
            sources.pop();
        }
        // Publish under the same lock to keep concurrent updates in order.
        let total = sources
            .iter()
            .flatten()
            .copied()
            .fold(0, usize::saturating_add);
        self.active.set(total.try_into().unwrap_or(i64::MAX));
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
            Sample::Active(count) => self.set_active(0, Some(count)),
            Sample::Attempt { elapsed, .. } => self.attempts.observe(elapsed.as_secs_f64()),
            Sample::Finished(kind) => self.finished[finish_index(kind)].inc(),
            Sample::Gap => self.gaps.inc(),
            _ => {}
        }
    }
}

struct Subscription {
    metrics: Prometheus,
    slot: usize,
}

impl Observer for Subscription {
    fn record(&self, sample: Sample) {
        if let Sample::Active(count) = sample {
            self.metrics.set_active(self.slot, Some(count));
        } else {
            self.metrics.record(sample);
        }
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        self.metrics.set_active(self.slot, None);
    }
}
