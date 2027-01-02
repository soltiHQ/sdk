//! Execution backends for application workloads.

use std::{future::pending, sync::Arc};

use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::{Cleanup, Command, Error, Output, Stream, group};

/// A trusted process backend. Implement this for a mock or another local host.
///
/// Check cancellation before executing, validate the command and sanitize all
/// outputs before publishing. [`Command::replay`] applies the real output
/// policy to a deterministic transcript without running a native process.
pub trait Executor: Send + Sync {
    /// Runs one invocation. Nonzero exits remain available for inspection.
    ///
    /// # Errors
    /// Returns validation, admission, cancellation or execution errors.
    fn execute(
        &self,
        command: &Command,
        cancel: impl Future<Output = ()> + Send,
        emit: impl FnMut(Stream, &[u8]) + Send,
    ) -> impl Future<Output = Result<Output, Error>> + Send;

    // Existing third-party executors own their cancellation contract.
    #[doc(hidden)]
    fn execute_tracked(
        &self,
        command: &Command,
        cancel: impl Future<Output = ()> + Send,
        emit: impl FnMut(Stream, &[u8]) + Send,
        _cleanup: Cleanup,
    ) -> impl Future<Output = Result<Output, Error>> + Send {
        self.execute(command, cancel, emit)
    }
}

/// Host-local process budget shared across clones and deferred cleanup.
///
/// Admission is immediate. A dropped caller cannot release a slot while
/// its process group is still in the owner's cancellation path. The budget
/// applies to calls through this instance, independently of a task supervisor.
/// Direct [`Command::run`] calls do not participate.
#[derive(Clone, Debug)]
pub struct Local {
    slots: Arc<Semaphore>,
    limit: u32,
}

impl Local {
    /// Creates a budget of 1 to `min(u32::MAX, Semaphore::MAX_PERMITS)` groups.
    ///
    /// # Errors
    /// Rejects zero and out-of-range limits.
    pub fn new(max_groups: usize) -> Result<Self, Error> {
        if !(1..=Semaphore::MAX_PERMITS.min(u32::MAX as usize)).contains(&max_groups) {
            return Err(Error::Invalid("invalid process limit"));
        }
        Ok(Self {
            slots: Arc::new(Semaphore::new(max_groups)),
            limit: max_groups as u32,
        })
    }

    /// Number of slots available at the time of the call.
    pub fn available(&self) -> usize {
        self.slots.available_permits()
    }

    /// Waits for all process owners to finish. Stop submitting work first.
    /// This does not close the executor or wait for callers' final output drains.
    pub async fn drain(&self) {
        drop(self.slots.acquire_many(self.limit).await);
    }

    pub(super) fn admit(&self) -> Result<OwnedSemaphorePermit, Error> {
        Arc::clone(&self.slots)
            .try_acquire_owned()
            .map_err(|_| Error::Busy)
    }

    /// Runs a command under this budget.
    ///
    /// # Errors
    /// As [`Command::run`], plus [`Error::Busy`] when all slots are occupied.
    pub async fn run(&self, command: &Command) -> Result<Output, Error> {
        self.execute(command, pending(), |_, _| {}).await
    }

    /// Runs with a local inspector and a separate sanitized output callback.
    /// As with [`Command::inspect_until`], the inspector sees sensitive data.
    ///
    /// # Errors
    /// As [`Command::inspect_until`], plus [`Error::Busy`] at capacity.
    pub async fn inspect_until(
        &self,
        command: &Command,
        cancel: impl Future<Output = ()>,
        inspect: impl FnMut(Stream, &[u8]),
        emit: impl FnMut(Stream, &[u8]),
    ) -> Result<Output, Error> {
        group::run(
            command,
            Some(self),
            cancel,
            inspect,
            emit,
            Cleanup::default(),
        )
        .await
    }
}

impl Executor for Local {
    async fn execute(
        &self,
        command: &Command,
        cancel: impl Future<Output = ()> + Send,
        emit: impl FnMut(Stream, &[u8]) + Send,
    ) -> Result<Output, Error> {
        self.execute_tracked(command, cancel, emit, Cleanup::default())
            .await
    }

    async fn execute_tracked(
        &self,
        command: &Command,
        cancel: impl Future<Output = ()> + Send,
        emit: impl FnMut(Stream, &[u8]) + Send,
        cleanup: Cleanup,
    ) -> Result<Output, Error> {
        group::run(command, Some(self), cancel, |_, _| {}, emit, cleanup).await
    }
}
