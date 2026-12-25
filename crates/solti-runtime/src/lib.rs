//! Run ordinary Rust functions and reusable [`Workload`] implementations on Tenure.
//!
//! ```
//! use solti_runtime::{Context, Runtime};
//! # #[tokio::main(flavor = "current_thread")]
//! # async fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let runtime = Runtime::new()?;
//! let job = runtime.submit("scan", |ctx: Context, items: Vec<u32>| async move {
//!     ctx.emit("counting");
//!     Ok::<_, std::io::Error>(items.len())
//! }, vec![4, 5])?;
//! assert_eq!(job.await.result?, 2);
//! runtime.shutdown(std::time::Duration::ZERO).await;
//! # Ok(()) }
//! ```
//!
//! Keys, retries, timeouts, ownership transfer and events come from one
//! [`Supervisor`]. Keep a runtime clone alive while waiting for work.
//! A parent waiting on a child under the same concurrency cap can deadlock.
//! Call a second workload directly with the current context for inline work.

use std::{sync::Arc, time::Duration};

// Keep the existing nested path. The facade documents solti::tenure.
#[doc(hidden)]
pub use tenure;
pub use tenure::{
    AttemptError, CancelResult, Completion, ConcurrencyLimit, Config, ConfigError, Control, Handle,
    Key, StopReason, SubmissionId, SubmitError, Supervisor, TaskError, observe, policy,
};

mod context;
mod output;
#[doc(hidden)]
pub use context::RegisterCleanup;
pub use context::{Context, ExecutionId, Progress};
pub use output::{Output, OutputSink, Record, Stream};

#[cfg(any(feature = "test-util", test))]
pub mod test_util;
#[cfg(feature = "workflow")]
pub mod workflow;

/// A reusable operation over typed input. No serialization is required.
///
/// Each attempt has its own context. Implementations may use shared application
/// state through `&self`. Async functions taking `(Context, I)` work directly.
pub trait Workload<I>: Send + Sync + 'static {
    /// The application's result.
    type Output: Send + 'static;
    /// Original domain error, available to the retry policy.
    type Error: Send + 'static;

    /// Runs one attempt. Cooperate with cancellation when cleanup is needed.
    fn run(
        &self,
        ctx: Context,
        input: I,
    ) -> impl Future<Output = Result<Self::Output, Self::Error>> + Send;
}

impl<F, Fut, I, T, E> Workload<I> for F
where
    F: Fn(Context, I) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<T, E>> + Send,
    T: Send + 'static,
    E: Send + 'static,
{
    type Output = T;
    type Error = E;

    fn run(&self, ctx: Context, input: I) -> impl Future<Output = Result<T, E>> + Send {
        self(ctx, input)
    }
}

/// Entry point for local work. Clones share supervision and can route output
/// independently, for instance to a request-specific sink.
#[derive(Clone, Debug)]
pub struct Runtime {
    supervisor: Supervisor,
    output: Output,
}

impl From<Supervisor> for Runtime {
    fn from(supervisor: Supervisor) -> Self {
        Self {
            supervisor,
            output: Output::default(),
        }
    }
}

impl Runtime {
    /// Starts with Tenure's default configuration (no execution limits).
    ///
    /// # Errors
    /// Fails outside a Tokio runtime. Enable the Tokio time driver.
    pub fn new() -> Result<Self, ConfigError> {
        Self::with_config(Config::default())
    }

    /// Bounds admission and concurrency separately. Waiting keys are included
    /// in `max_keys`. Only running attempts consume concurrency permits.
    ///
    /// # Errors
    /// Fails outside Tokio or if a limit is invalid.
    pub fn with_config(config: Config) -> Result<Self, ConfigError> {
        Supervisor::with_config(config).map(Self::from)
    }

    /// Routes future submissions through this sink. Existing tasks are unchanged.
    #[must_use]
    pub fn with_output(mut self, output: impl OutputSink) -> Self {
        self.output = Output::new(output);
        self
    }

    /// Accesses the same supervisor for raw tasks, observation or control.
    pub fn supervisor(&self) -> &Supervisor {
        &self.supervisor
    }

    /// Consumes one input exactly once on admission to an attempt.
    /// This path accepts values that cannot be cloned. Use [`Self::task`]
    /// to configure retries on repeatable inputs.
    ///
    /// # Errors
    /// Returns the original admission error, including busy keys and capacity.
    pub fn submit<W, I>(
        &self,
        key: impl Into<Key>,
        workload: W,
        input: I,
    ) -> Result<Handle<W::Output, W::Error>, SubmitError>
    where
        W: Workload<I>,
        I: Send + 'static,
    {
        self.single(workload, input).submit(key)
    }

    /// Moves the input into one attempt with a Tenure timeout.
    ///
    /// The timer starts with the attempt. Zero permits one poll. Expiry drops
    /// the future and returns [`AttemptError::Timeout`] in the completion.
    ///
    /// # Errors
    /// Returns the same admission errors as [`Self::submit`].
    pub fn submit_with_timeout<W, I>(
        &self,
        key: impl Into<Key>,
        workload: W,
        input: I,
        timeout: Duration,
    ) -> Result<Handle<W::Output, W::Error>, SubmitError>
    where
        W: Workload<I>,
        I: Send + 'static,
    {
        self.single(workload, input).timeout(timeout).submit(key)
    }

    // Keep this builder private so a retry policy cannot consume the input twice.
    fn single<W, I>(
        &self,
        workload: W,
        input: I,
    ) -> tenure::TaskBuilder<
        '_,
        impl tenure::Task<Output = W::Output, Error = W::Error, Future: Send> + Send + use<W, I>,
    >
    where
        W: Workload<I>,
        I: Send + 'static,
    {
        let mut once = Some((workload, input));
        self.supervisor.task(self.adapt(move |ctx| {
            let Some((workload, input)) = once.take() else {
                unreachable!("single-attempt policy cannot restart")
            };
            async move { workload.run(ctx, input).await }
        }))
    }

    /// Returns Tenure's builder with typed policy, backoff, optional stable-run
    /// retry reset, timeout and replacement. Use the ID-guarded operation when
    /// acting on a previous snapshot or `replace_current` for atomic handoff.
    /// A timeout may drop an attempt without signalling its cancellation token.
    /// Give external processes their own shorter deadline for graceful cleanup.
    pub fn task<W, I>(
        &self,
        workload: W,
        input: I,
    ) -> tenure::TaskBuilder<
        '_,
        impl tenure::Task<Output = W::Output, Error = W::Error, Future: Send> + Send + use<W, I>,
    >
    where
        W: Workload<I>,
        I: Clone + Send + 'static,
    {
        let workload = Arc::new(workload);
        self.supervisor.task(self.adapt(move |ctx| {
            let workload = workload.clone();
            let input = input.clone();
            async move { workload.run(ctx, input).await }
        }))
    }

    fn adapt<F, Fut, T, E>(
        &self,
        mut run: F,
    ) -> impl tenure::Task<Output = T, Error = E, Future: Send> + Send + use<F, Fut, T, E>
    where
        F: FnMut(Context) -> Fut + Send + 'static,
        Fut: Future<Output = Result<T, E>> + Send + 'static,
        T: Send + 'static,
        E: Send + 'static,
    {
        let output = self.output.clone();
        let id = ExecutionId::next();
        #[cfg(feature = "tracing")]
        let parent = tracing::Span::current();
        move |task| {
            let ctx = Context::for_execution(task, output.clone(), id);
            #[cfg(feature = "tracing")]
            let span = tracing::info_span!(
                parent: &parent, "solti.attempt", execution=id.get(), attempt=ctx.attempt()
            );
            let future = run(ctx);
            #[cfg(feature = "tracing")]
            let future = tracing::Instrument::instrument(future, span);
            future
        }
    }

    /// Closes admission, signals cancellation and waits for the supervisor to drain.
    /// Additional stop requests can shorten active grace periods without changing
    /// the first accepted stop reason.
    pub async fn shutdown(&self, grace: Duration) {
        self.supervisor.shutdown(grace).await;
    }
}
