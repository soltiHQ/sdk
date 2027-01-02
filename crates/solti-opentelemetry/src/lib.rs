//! Instruments for an application-owned OpenTelemetry meter.
//! Use one observer per meter scope. The only attribute is the terminal
//! result class. Observer gaps restore the gauge and increment a counter.
use opentelemetry::{
    KeyValue,
    metrics::{Counter, Gauge, Histogram, Meter},
};

use solti_observe::{Observer, Sample, label};

/// Instruments bound to an application-supplied OpenTelemetry meter.
#[derive(Clone, Debug)]
pub struct OpenTelemetry {
    active: Gauge<u64>,
    attempts: Histogram<f64>,
    finished: Counter<u64>,
    gaps: Counter<u64>,
}

impl OpenTelemetry {
    /// Builds instruments without changing the global provider.
    pub fn new(meter: &Meter) -> Self {
        Self {
            active: meter.u64_gauge("solti.active.submissions").build(),
            attempts: meter
                .f64_histogram("solti.attempt.duration")
                .with_unit("s")
                // Match Prometheus seconds buckets. The SDK default's first
                // positive boundary would put everything under 5 s together.
                .with_boundaries(vec![
                    0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0,
                ])
                .build(),
            finished: meter.u64_counter("solti.finished").build(),
            gaps: meter.u64_counter("solti.observer.resyncs").build(),
        }
    }
}

impl Observer for OpenTelemetry {
    fn record(&self, sample: Sample) {
        match sample {
            Sample::Active(count) => self.active.record(count as u64, &[]),
            Sample::Attempt { elapsed, .. } => self.attempts.record(elapsed.as_secs_f64(), &[]),
            Sample::Finished(kind) => self
                .finished
                .add(1, &[KeyValue::new("result", label(kind))]),
            Sample::Gap => self.gaps.add(1, &[]),
            _ => {}
        }
    }
}
