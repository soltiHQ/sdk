//! Application-owned observers of one supervisor. Run [`observe`] on a
//! subscription from `runtime.supervisor().subscribe()` or `agent.subscribe()`.
//! Use one observer per registry or meter scope to avoid overwriting gauges.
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
                    if let Phase::Deciding { elapsed, result } = status.phase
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

/// Returns a fixed, low-cardinality outcome label.
pub fn label(kind: FinishKind) -> &'static str {
    match kind {
        FinishKind::Completed(AttemptResult::Success) => "success",
        FinishKind::Completed(AttemptResult::Failed) => "failed",
        FinishKind::Completed(AttemptResult::TimedOut) => "timeout",
        FinishKind::Completed(AttemptResult::Panicked) => "panic",
        FinishKind::Cancelled => "cancelled",
        FinishKind::Superseded => "superseded",
        FinishKind::PolicyPanicked => "policy_panic",
        FinishKind::Interrupted => "interrupted",
        _ => "other",
    }
}
