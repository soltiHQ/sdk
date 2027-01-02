//! Deterministic, cancellable contexts and an in-memory output recorder for tests.

use std::{
    fmt,
    sync::{Arc, Mutex},
};

use crate::{Context, ExecutionId, Key, Output, OutputSink, Progress, Record, Stream};

/// Owned copy of a record for assertions.
#[derive(Clone, Eq, PartialEq)]
pub struct Captured {
    /// Local execution.
    pub execution: ExecutionId,
    /// Progress reported by the handler.
    pub progress: Option<Progress>,
    /// Key of the submission.
    pub key: Key,
    /// One-based attempt number.
    pub attempt: u32,
    /// Desired resource revision if supplied.
    pub revision: Option<u64>,
    /// Record origin.
    pub stream: Stream,
    /// Exact payload.
    pub bytes: Vec<u8>,
}

impl fmt::Debug for Captured {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Captured")
            .field("stream", &self.stream)
            .field("attempt", &self.attempt)
            .field("length", &self.bytes.len())
            .finish_non_exhaustive()
    }
}

/// Unbounded sink for finite tests. Clones share the same buffer.
#[derive(Debug, Clone, Default)]
pub struct Recorder(Arc<Mutex<Vec<Captured>>>);

impl Recorder {
    /// Takes all records since the previous call.
    pub fn take(&self) -> Vec<Captured> {
        std::mem::take(&mut *self.0.lock().unwrap_or_else(|e| e.into_inner()))
    }
}

impl OutputSink for Recorder {
    fn write(&self, record: Record<'_>) {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(Captured {
                execution: record.execution,
                progress: record.progress,
                key: record.key.clone(),
                attempt: record.attempt,
                stream: record.stream,
                revision: record.revision,
                bytes: record.bytes.to_vec(),
            });
    }
}

/// Standalone submission with cancellation and captured output.
#[derive(Debug)]
pub struct TestContext {
    id: ExecutionId,
    inner: tenure::test_util::TestContext,
    recorder: Recorder,
}

impl TestContext {
    /// Creates a test submission without starting a supervisor.
    pub fn new(key: impl Into<Key>) -> Self {
        Self {
            id: ExecutionId::next(),
            inner: tenure::test_util::TestContext::new(key),
            recorder: Recorder::default(),
        }
    }

    /// Advances the attempt counter, starting at one.
    pub fn next_attempt(&mut self) -> Context {
        Context::for_execution(
            self.inner.next_attempt(),
            Output::new(self.recorder.clone()),
            self.id,
        )
    }

    /// Signals all attempts of this submission.
    pub fn cancel(&self) {
        self.inner.cancel();
    }

    /// Returns the output shared across attempts.
    pub fn recorder(&self) -> &Recorder {
        &self.recorder
    }
}
