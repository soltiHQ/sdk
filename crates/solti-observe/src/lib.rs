//! Application-owned observers of one supervisor. Run [`observe`] on a
//! subscription from `runtime.supervisor().subscribe()` or `agent.subscribe()`.
//! Use a separate sink per subscription. To share a Prometheus registry,
//! call `Prometheus::observer()` once per supervisor.
//! Use one OpenTelemetry observer per meter scope.
//! Lag is reported explicitly. A snapshot restores the gauge, while counters
//! and durations can only cover observed changes.

mod history;
mod output;
pub use history::History;
pub use output::{OutputError, OutputFeed, OutputRecord, OutputSender, output};

use solti_runtime::observe::{
    AttemptResult, Change, Events, FinishKind, Phase, RecvError, Snapshot,
};
use std::{collections::HashMap, time::Duration};

/// A bounded-cardinality observation without keys, inputs or error messages.
#[derive(Debug, Clone, Copy, PartialEq)]
#[non_exhaustive]
pub enum Sample {
    /// Live submissions, including pending replacements.
    Active(usize),
    /// An attempt reached a policy decision.
    Attempt {
        /// Elapsed execution time.
        elapsed: Duration,
        /// A fixed outcome classification.
        result: AttemptResult,
    },
    /// Terminal outcome of one submission.
    Finished(FinishKind),
    /// Cursor overflow forced a resync. Further history can be unavailable.
    Gap,
}

/// Implement on a metrics adapter, supply a closure, or pair two adapters.
pub trait Observer {
    /// Records one sample synchronously. Avoid blocking on the exporter.
    fn record(&self, sample: Sample);
}

impl<F: Fn(Sample)> Observer for F {
    fn record(&self, sample: Sample) {
        self(sample);
    }
}

impl<A: Observer, B: Observer> Observer for (A, B) {
    fn record(&self, sample: Sample) {
        self.0.record(sample);
        self.1.record(sample);
    }
}

/// Follows complete supervisor batches until shutdown. The active gauge
/// updates after processing both sides of a replacement.
pub async fn observe((initial, mut events): (Snapshot, Events), sink: impl Observer) {
    let ids = |snapshot: Snapshot| {
        snapshot
            .submissions
            .into_iter()
            .map(|s| (s.id, matches!(s.phase, Phase::Deciding { .. })))
            .collect::<HashMap<_, _>>()
    };
    let mut active = ids(initial);
    sink.record(Sample::Active(active.len()));
    loop {
        let event = match events.recv().await {
            Ok(event) => event,
            Err(RecvError::Lagged(_)) => {
                sink.record(Sample::Gap);
                active = ids(events.resync());
                sink.record(Sample::Active(active.len()));
                continue;
            }
            Err(_) => break,
        };
        let before = active.len();
        for change in event.changes.iter() {
            match change {
                Change::Updated(status) => {
                    // A stop request can republish the same decision.
                    let previous =
                        active.insert(status.id, matches!(status.phase, Phase::Deciding { .. }));
                    if let Phase::Deciding {
                        elapsed, result, ..
                    } = status.phase
                        && previous != Some(true)
                    {
                        sink.record(Sample::Attempt { elapsed, result });
                    }
                }
                Change::Finished { id, result, .. } => {
                    active.remove(id);
                    sink.record(Sample::Finished(*result));
                }
                _ => {}
            }
        }
        if before != active.len() {
            sink.record(Sample::Active(active.len()));
        }
    }
}

/// Fixed terminal classes in the order used by [`finish_index`].
#[doc(hidden)]
pub const FINISH_LABELS: [&str; 9] = [
    "success",
    "failed",
    "timeout",
    "panic",
    "cancelled",
    "superseded",
    "policy_panic",
    "interrupted",
    "other",
];

/// Slot in the fixed outcome table shared with metrics exporters.
#[doc(hidden)]
pub const fn finish_index(kind: FinishKind) -> usize {
    match kind {
        FinishKind::Completed(AttemptResult::Success) => 0,
        FinishKind::Completed(AttemptResult::Failed) => 1,
        FinishKind::Completed(AttemptResult::TimedOut) => 2,
        FinishKind::Completed(AttemptResult::Panicked) => 3,
        FinishKind::Cancelled => 4,
        FinishKind::Superseded => 5,
        FinishKind::PolicyPanicked => 6,
        FinishKind::Interrupted => 7,
        _ => 8,
    }
}

/// Returns a fixed, low-cardinality outcome label.
pub const fn label(kind: FinishKind) -> &'static str {
    FINISH_LABELS[finish_index(kind)]
}
