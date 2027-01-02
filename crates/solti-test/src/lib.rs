//! Standalone contexts, output recording and deterministic workload tests.
//!
//! A [`MockWorkload`] returns exactly the supplied sequence of typed results.
//! A [`TestContext`] controls attempt numbers, cancellation and output without
//! starting a supervisor. Enable `process` to replay command transcripts.
//!
//! ```
//! use solti_runtime::Workload;
//! use solti_test::{MockWorkload, TestContext};
//!
//! # #[tokio::main(flavor = "current_thread")]
//! # async fn main() {
//! let mut test = TestContext::new("inspect");
//! let mock = MockWorkload::new([Err("busy"), Ok(7)]);
//! assert_eq!(mock.run(test.next_attempt(), 42).await, Err("busy"));
//! assert_eq!(mock.run(test.next_attempt(), 42).await, Ok(7));
//! let calls = mock.take();
//! assert_eq!(calls[1].attempt, 2);
//! assert_eq!(calls[0].execution, calls[1].execution);
//! mock.assert_done();
//! # }
//! ```

#![forbid(unsafe_code)]

use std::fmt;

pub use solti_runtime::test_util::*;
use solti_runtime::{Context, ExecutionId, Key, Workload};

mod script;
use script::Script;

#[cfg(feature = "process")]
mod process;
#[cfg(feature = "process")]
pub use process::{MockExecutor, ProcessCall, Transcript};

/// One observed workload attempt, including its original input.
#[derive(Clone)]
pub struct Call<I> {
    /// Local execution identifier shared by retries.
    pub execution: ExecutionId,
    /// Supervisor key or standalone test key.
    pub key: Key,
    /// One-based attempt number.
    pub attempt: u32,
    /// Desired resource revision, if provided.
    pub revision: Option<u64>,
    /// Cancellation state when the mock received this call.
    pub cancelled: bool,
    /// Original typed input. Debug formatting omits it.
    pub input: I,
}

impl<I> fmt::Debug for Call<I> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Call")
            .field("execution", &self.execution)
            .field("attempt", &self.attempt)
            .field("revision", &self.revision)
            .field("cancelled", &self.cancelled)
            .finish_non_exhaustive()
    }
}

/// Finite, ordered workload responses and shared call history.
///
/// Every polled invocation consumes one response, even when the context
/// already signals cancellation. Calls beyond the script panic. A supervisor
/// can catch this panic, so use [`Self::assert_done`] to check exact cardinality.
/// No input, success or error type needs to implement `Clone`.
pub struct MockWorkload<I, T, E> {
    script: Script<Call<I>, Result<T, E>>,
}

impl<I, T, E> Clone for MockWorkload<I, T, E> {
    fn clone(&self) -> Self {
        Self {
            script: self.script.clone(),
        }
    }
}

impl<I, T, E> fmt::Debug for MockWorkload<I, T, E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MockWorkload")
            .field("remaining", &self.remaining())
            .finish_non_exhaustive()
    }
}

impl<I, T, E> MockWorkload<I, T, E> {
    /// Queues responses in iteration order. Clones share the same sequence.
    pub fn new(replies: impl IntoIterator<Item = Result<T, E>>) -> Self {
        Self {
            script: Script::new(replies),
        }
    }

    /// Takes all recorded attempts since the last call, preserving order.
    pub fn take(&self) -> Vec<Call<I>> {
        self.script.take()
    }

    /// Number of unconsumed responses.
    pub fn remaining(&self) -> usize {
        self.script.remaining()
    }

    /// Checks that every scripted response was used exactly once.
    ///
    /// # Panics
    /// Panics if calls were missing or the mock was invoked too many times.
    #[track_caller]
    pub fn assert_done(&self) {
        self.script.assert_done();
    }
}

impl<I, T, E> Workload<I> for MockWorkload<I, T, E>
where
    I: Send + 'static,
    T: Send + 'static,
    E: Send + 'static,
{
    type Output = T;
    type Error = E;

    async fn run(&self, ctx: Context, input: I) -> Result<T, E> {
        self.script.next(Call {
            execution: ctx.id(),
            key: ctx.key().clone(),
            attempt: ctx.attempt(),
            revision: ctx.revision(),
            cancelled: ctx.is_cancelled(),
            input,
        })
    }
}

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeExamples;
