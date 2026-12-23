use solti_runtime::observe::{Change, Event};
use std::{collections::VecDeque, num::NonZeroUsize};

/// Recent terminal changes from one Tenure cursor, oldest first. Contains
/// keys and attempt counts, never application inputs, results or errors.
/// Feed each batch from `Events::recv`. On lag, mark the gap and resync the
/// same cursor. The missing terminal events cannot be reconstructed.
#[derive(Debug)]
pub struct History {
    limit: NonZeroUsize,
    entries: VecDeque<Change>,
    gaps: u64,
}

impl History {
    /// Retain up to `limit` terminal changes. Storage grows only on demand.
    pub fn new(limit: NonZeroUsize) -> Self {
        Self {
            limit,
            entries: VecDeque::new(),
            gaps: 0,
        }
    }

    /// Record only terminal changes. Older entries are evicted first.
    pub fn record(&mut self, event: &Event) {
        for change in &*event.changes {
            if matches!(change, Change::Finished { .. }) {
                if self.entries.len() == self.limit.get() {
                    self.entries.pop_front();
                }
                self.entries.push_back(change.clone());
            }
        }
    }

    /// Indicate a cursor overflow.
    pub fn mark_gap(&mut self) {
        self.gaps = self.gaps.saturating_add(1);
    }

    /// Number of known gaps in the supplied stream.
    pub fn gaps(&self) -> u64 {
        self.gaps
    }

    /// Borrow the retained changes without allocating.
    pub fn entries(&self) -> impl DoubleEndedIterator<Item = &Change> + ExactSizeIterator {
        self.entries.iter()
    }
}
