use crate::{Key, Output, OutputSink, Record, Stream};
use std::sync::Weak;
use std::sync::atomic::{AtomicU64, Ordering};
use tenure::TaskContext;

type Owner = (
    Box<dyn FnOnce(bool) + Send + Sync>,
    std::pin::Pin<Box<dyn Future<Output = ()> + Send + Sync>>,
);

/// Agent hook shared by the SDK adapters. Each owner reports its own cleanup.
#[doc(hidden)]
pub type RegisterCleanup = dyn Fn() -> Owner + Send + Sync;

/// One SDK execution across attempts. Process-local, independent of the
/// supervisor's own submission ID. Never use this value for durable deduplication.
#[derive(Debug, Clone, Copy, Eq, PartialEq, Hash)]
pub struct ExecutionId(u64);

impl ExecutionId {
    pub(crate) fn next() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self(NEXT.fetch_add(1, Ordering::Relaxed))
    }

    /// The local sequence number.
    pub fn get(self) -> u64 {
        self.0
    }
}

/// Application-defined progress in consistent units.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub struct Progress {
    /// Amount already processed.
    pub completed: u64,
    /// Expected total, if known.
    pub total: Option<u64>,
}

/// One execution attempt. Clones observe the same stop signal.
#[derive(Clone, Debug)]
pub struct Context {
    task: TaskContext,
    id: ExecutionId,
    output: Output,
    revision: Option<u64>,
    cleanup: Option<Weak<RegisterCleanup>>,
}

impl Context {
    /// Adapts a raw Tenure attempt without creating another task.
    pub fn new(task: TaskContext, output: Output) -> Self {
        Self::for_execution(task, output, ExecutionId::next())
    }

    pub(crate) fn for_execution(task: TaskContext, output: Output, id: ExecutionId) -> Self {
        Self {
            id,
            task,
            output,
            revision: None,
            cleanup: None,
        }
    }

    // Retaining a Context must neither prolong an attempt nor allow a new
    // process to start once the agent has closed registration.
    #[doc(hidden)]
    pub fn with_cleanup(mut self, cleanup: Weak<RegisterCleanup>) -> Self {
        self.cleanup = Some(cleanup);
        self
    }

    #[doc(hidden)]
    pub fn register_cleanup<E>(&self, closed: E) -> Result<Option<Owner>, E> {
        self.cleanup
            .as_ref()
            .map(|hook| {
                let register = hook.upgrade().ok_or(closed)?;
                Ok(register())
            })
            .transpose()
    }

    /// Local identity shared by retries of the same execution.
    pub fn id(&self) -> ExecutionId {
        self.id
    }

    /// Current output route. Clone it to add a task-specific sink with tee.
    pub fn output(&self) -> &Output {
        &self.output
    }

    /// Overrides the output route for this context and its subsequent clones.
    #[must_use]
    pub fn with_output(mut self, output: impl OutputSink) -> Self {
        self.output = Output::new(output);
        self
    }

    /// Reports progress separately from log text and the final result.
    pub fn progress(&self, completed: u64, total: Option<u64>) {
        self.publish(Stream::Progress, &[], Some(Progress { completed, total }));
    }

    /// Sets the desired revision for this invocation and its children.
    #[must_use]
    pub fn with_revision(mut self, revision: u64) -> Self {
        self.revision = Some(revision);
        self
    }

    /// Returns the resource revision when supplied by the caller.
    pub fn revision(&self) -> Option<u64> {
        self.revision
    }

    /// Logical key owned by the current submission.
    pub fn key(&self) -> &Key {
        self.task.key()
    }

    /// One-based attempt within the submission.
    pub fn attempt(&self) -> u32 {
        self.task.attempt()
    }

    /// Returns whether cancellation has been requested.
    pub fn is_cancelled(&self) -> bool {
        self.task.is_cancelled()
    }

    /// Waits for cancellation, including replacement and shutdown.
    pub async fn cancelled(&self) {
        self.task.cancelled().await
    }

    /// Drops the supplied future on cancellation. Use only for cancel-safe work.
    pub async fn run_until_cancelled<F: Future>(&self, future: F) -> Option<F::Output> {
        self.task.run_until_cancelled(future).await
    }

    /// Sends one application message to the configured output sink.
    pub fn emit(&self, message: impl AsRef<str>) {
        self.write(Stream::Message, message.as_ref().as_bytes());
    }

    /// Forwards one record. Redact secrets before publishing any bytes.
    pub fn write(&self, stream: Stream, bytes: impl AsRef<[u8]>) {
        self.publish(stream, bytes.as_ref(), None);
    }

    fn publish(&self, stream: Stream, bytes: &[u8], progress: Option<Progress>) {
        self.output.write(Record {
            execution: self.id,
            progress,
            key: self.key(),
            attempt: self.attempt(),
            revision: self.revision,
            stream,
            bytes,
        });
    }
}
