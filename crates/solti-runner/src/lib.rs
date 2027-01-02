//! Bounded, keyed work for daemons. A [`Runner`] binds one typed workload to
//! its own runtime. Different keys may proceed concurrently. Pending entries
//! wait outside Tenure, leaving attempt permits available.
//!
//! [`Admission::Join`] compares an explicit application-provided identity
//! within one key. The existing input, name and cancellation signal win.
//! Results are shared through `Arc`. Only [retries](Runner::with_retries) require
//! a cloneable input.
//!
//! ```
//! use solti_runner::{Admission, Config, Runner};
//! use solti_runtime::Context;
//!
//! # #[tokio::main(flavor="current_thread")]
//! # async fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let worker = Runner::new(|_: Context, n: u32| async move {
//!     Ok::<_, ()>(n * 2)
//! }, Config::default())?;
//! let job = worker.submit("disk", "scan", 21, Admission::Queue)?;
//! assert_eq!(job.wait().await?.result.as_ref().ok(), Some(&42));
//! worker.shutdown().await;
//! # Ok(()) }
//! ```

pub use solti_runtime::ConcurrencyLimit;
use solti_runtime::{
    Completion, ConfigError, Handle, Key, Runtime, SubmitError, Supervisor, Workload,
    policy::Restart,
};
use std::{
    collections::{BTreeMap, VecDeque, btree_map::Entry},
    fmt,
    sync::{Arc, Mutex, MutexGuard, OnceLock},
    time::{Duration, SystemTime},
};
use thiserror::Error;
use tokio_util::sync::CancellationToken;

/// Bounded admission policy for a key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Admission {
    /// Fail immediately when another job holds the key.
    Reject,
    /// Wait in FIFO order.
    Queue,
    /// Reuse a matching active or queued job. Otherwise enqueue.
    Join(String),
}

/// Bounds include both running and queued jobs. A join consumes no new slot.
#[derive(Clone, Debug)]
pub struct Config {
    /// Maximum jobs across all keys.
    pub capacity: usize,
    /// Maximum jobs for one key.
    pub per_key: usize,
    /// Local attempt cap for [`Runner::new`]. Ignored by [`Runner::with_concurrency_limit`].
    pub max_concurrent_attempts: usize,
    /// Time allowed for cooperative cancellation before Tenure drops a future.
    pub grace: Duration,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            capacity: 256,
            per_key: 32,
            max_concurrent_attempts: 16,
            grace: Duration::from_secs(5),
        }
    }
}

/// Admission, configuration and driver errors. Application errors stay in the
/// typed Tenure completion returned from [`Job::wait`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum Error {
    /// The runtime could not start.
    #[error(transparent)]
    Runtime(#[from] ConfigError),
    /// A bound is zero.
    #[error("capacity and per-key capacity must be positive")]
    InvalidCapacity,
    /// Key has at least one outstanding submission.
    #[error("key busy")]
    Busy,
    /// A global or per-key bound would be exceeded.
    #[error("runner capacity exhausted")]
    Full,
    /// Shutdown closed admission.
    #[error("runner closed")]
    Closed,
    /// A queued job was cancelled before it reached the supervisor.
    #[error("cancelled before dispatch")]
    Cancelled,
    /// Supervisor rejected a dispatched job.
    #[error(transparent)]
    Admission(#[from] SubmitError),
    /// Driver was dropped before publishing a terminal result.
    #[error("execution driver interrupted")]
    Interrupted,
}

/// Slot position. The front may be waiting for a concurrency permit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    /// Waiting for an earlier job on the same key.
    Queued,
    /// Owns the key until termination.
    Running,
}

/// Metadata for an admitted job. Names are labels, never cancellation targets.
#[derive(Clone, Debug)]
pub struct Active {
    /// Exclusivity key.
    pub key: String,
    /// Application label.
    pub name: String,
    /// Slot position.
    pub phase: Phase,
    /// Wall-clock admission time.
    pub created_at: SystemTime,
}

type ResultRef<T, E> = Result<Arc<Completion<T, E>>, Error>;

struct Shared<T, E> {
    name: String,
    created_at: SystemTime,
    join: Option<String>,
    turn: Option<CancellationToken>,
    stop: CancellationToken,
    done: CancellationToken,
    result: OnceLock<ResultRef<T, E>>,
}

/// Cloneable ticket for one admitted job. Dropping it detaches the caller.
/// All holders have cancellation authority. Await [`Self::wait`] to observe cleanup.
pub struct Job<T, E>(Arc<Shared<T, E>>);

impl<T, E> Clone for Job<T, E> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<T, E> fmt::Debug for Job<T, E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Job")
            .field("name", &self.name())
            .field("finished", &self.is_finished())
            .finish_non_exhaustive()
    }
}

impl<T, E> Job<T, E> {
    /// Label of the first compatible submission.
    pub fn name(&self) -> &str {
        &self.0.name
    }
    /// Signals just this job, even when another submission reused its label.
    pub fn cancel(&self) {
        self.0.stop.cancel();
    }
    /// Checks whether the result is available.
    pub fn is_finished(&self) -> bool {
        self.0.done.is_cancelled()
    }
    /// Waits for the same result from any number of tasks. Cancel-safe.
    ///
    /// # Errors
    /// Returns a dispatch or interruption error for jobs without a completion.
    pub async fn wait(&self) -> ResultRef<T, E> {
        solti_runtime::tenure::wait_isolated(self.0.done.cancelled()).await;
        self.0
            .result
            .get()
            .cloned()
            .unwrap_or(Err(Error::Interrupted))
    }
}

struct Book<T, E> {
    slots: BTreeMap<String, VecDeque<Job<T, E>>>,
    len: usize,
    publishing: usize,
    closed: bool,
}

struct Registry<T, E> {
    book: Mutex<Book<T, E>>,
    stop: CancellationToken,
    drained: CancellationToken,
}

impl<T, E> Registry<T, E> {
    fn lock(&self) -> MutexGuard<'_, Book<T, E>> {
        self.book.lock().unwrap_or_else(|e| e.into_inner())
    }
    fn close(&self) {
        let empty = {
            let mut book = self.lock();
            book.closed = true;
            book.len == 0 && book.publishing == 0
        };
        self.stop.cancel();
        if empty {
            self.drained.cancel();
        }
    }
}

// A guard exists before spawn. Even dropping an unpolled future releases the slot.
struct Reservation<T, E> {
    registry: Arc<Registry<T, E>>,
    key: Key,
    job: Job<T, E>,
}

impl<T, E> Drop for Reservation<T, E> {
    fn drop(&mut self) {
        let next = {
            let mut book = self.registry.lock();
            let Some(queue) = book.slots.get_mut(self.key.as_str()) else {
                return;
            };
            let Some(index) = queue
                .iter()
                .position(|other| Arc::ptr_eq(&other.0, &self.job.0))
            else {
                return;
            };
            queue.remove(index);
            let next = if queue.is_empty() {
                book.slots.remove(self.key.as_str());
                None
            } else if index == 0 {
                queue.front().and_then(|j| j.0.turn.clone())
            } else {
                None
            };
            book.len -= 1;
            book.publishing += 1;
            next.filter(|_| !book.closed)
        };
        self.job.0.done.cancel();
        if let Some(turn) = next {
            turn.cancel();
        }
        let drained = {
            let mut book = self.registry.lock();
            book.publishing -= 1;
            book.closed && book.len == 0 && book.publishing == 0
        };
        if drained {
            self.registry.drained.cancel();
        }
    }
}

// Only with_retries can supply this function. Keep the single-attempt path
// available to inputs that cannot be cloned.
type Retries<I> = (u32, fn(&I) -> I);
struct Repeat<I> {
    input: I,
    copy: fn(&I) -> I,
}

impl<I> Clone for Repeat<I> {
    fn clone(&self) -> Self {
        Self {
            input: (self.copy)(&self.input),
            copy: self.copy,
        }
    }
}

// Each submitted job keeps its settings even if the runner is reconfigured.
struct Execution<I> {
    runtime: Runtime,
    timeout: Option<Duration>,
    retries: Option<Retries<I>>,
}

impl<I> Clone for Execution<I> {
    fn clone(&self) -> Self {
        Self {
            runtime: self.runtime.clone(),
            timeout: self.timeout,
            retries: self.retries,
        }
    }
}

type Launch<I, T, E> =
    dyn Fn(&Execution<I>, Key, I) -> Result<Handle<T, E>, SubmitError> + Send + Sync;

impl<T, E> Reservation<T, E> {
    async fn drive<I>(
        &self,
        execution: &Execution<I>,
        launch: &Launch<I, T, E>,
        input: I,
        grace: Duration,
    ) -> ResultRef<T, E> {
        let state = &self.job.0;
        if let Some(turn) = &state.turn {
            tokio::select! {
                biased;
                () = state.stop.cancelled() => return Err(Error::Cancelled),
                () = turn.cancelled() => {}
            }
        }
        // Close can race a turn granted before stop reached this child.
        if self.registry.lock().closed || state.stop.is_cancelled() {
            return Err(Error::Cancelled);
        }
        let mut task = match launch(execution, self.key.clone(), input) {
            Err(SubmitError::Closed) if state.stop.is_cancelled() => return Err(Error::Cancelled),
            other => other?,
        };
        let done = tokio::select! {
            biased;
            () = state.stop.cancelled() => {
                let _ = task.cancel(grace);
                task.await
            }
            done = &mut task => done,
        };
        Ok(Arc::new(done))
    }
}

/// Keyed executor with bounded waiting, shared completions and targeted cancellation.
/// Keep it alive (or in an `Arc`) until shutdown. Drop signals outstanding work.
pub struct Runner<I, T, E> {
    config: Config,
    shared_limit: bool,
    execution: Arc<Execution<I>>,
    launch: Arc<Launch<I, T, E>>,
    registry: Arc<Registry<T, E>>,
    executor: tokio::runtime::Handle,
}

impl<I, T, E> fmt::Debug for Runner<I, T, E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let jobs = self.registry.lock().len;
        let mut debug = f.debug_struct("Runner");
        debug
            .field("attempt_timeout", &self.execution.timeout)
            .field(
                "max_retries",
                &self.execution.retries.map_or(0, |(limit, _)| limit),
            );
        if self.shared_limit {
            debug
                .field("concurrency_limit", &"shared")
                .field("capacity", &self.config.capacity)
                .field("per_key", &self.config.per_key)
                .field("grace", &self.config.grace);
        } else {
            debug.field("config", &self.config);
        }
        debug.field("jobs", &jobs).finish_non_exhaustive()
    }
}

impl<I, T, E> Drop for Runner<I, T, E> {
    fn drop(&mut self) {
        self.registry.close();
    }
}

impl<I: Send + 'static, T: Send + Sync + 'static, E: Send + Sync + 'static> Runner<I, T, E> {
    /// Constructs a runner on the current Tokio runtime.
    ///
    /// # Errors
    /// Fails without an entered runtime or with invalid bounds.
    pub fn new(
        workload: impl Workload<I, Output = T, Error = E>,
        config: Config,
    ) -> Result<Self, Error> {
        Self::build(workload, config, None)
    }

    /// Replaces `config.max_concurrent_attempts` with a shared attempt limit.
    /// Each runner owns its queues, keys, event stream and shutdown.
    /// A parent awaiting a child under the same exhausted limit can deadlock.
    ///
    /// ```
    /// use solti_runner::{ConcurrencyLimit, Config, Runner};
    /// use solti_runtime::Context;
    ///
    /// # #[tokio::main(flavor="current_thread")]
    /// # async fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// async fn work(_: Context, input: u32) -> Result<u32, ()> { Ok(input) }
    ///
    /// let limit = ConcurrencyLimit::new(8)?;
    /// let a = Runner::with_concurrency_limit(work, Config::default(), limit.clone())?;
    /// let b = Runner::with_concurrency_limit(work, Config::default(), limit)?;
    /// a.shutdown().await;
    /// b.shutdown().await;
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    /// Fails outside Tokio or with invalid queue bounds.
    pub fn with_concurrency_limit(
        workload: impl Workload<I, Output = T, Error = E>,
        config: Config,
        limit: ConcurrencyLimit,
    ) -> Result<Self, Error> {
        Self::build(workload, config, Some(limit))
    }

    fn build(
        workload: impl Workload<I, Output = T, Error = E>,
        config: Config,
        limit: Option<ConcurrencyLimit>,
    ) -> Result<Self, Error> {
        if config.capacity == 0 || config.per_key == 0 {
            return Err(Error::InvalidCapacity);
        }
        let bounds = solti_runtime::Config::default().with_max_keys(config.capacity);
        let shared_limit = limit.is_some();
        let runtime = match limit {
            Some(limit) => Runtime::from(Supervisor::with_concurrency_limit(bounds, limit)?),
            None => Runtime::with_config(
                bounds.with_max_concurrent_attempts(config.max_concurrent_attempts),
            )?,
        };
        let workload = Arc::new(workload);
        let launch: Arc<Launch<I, T, E>> = Arc::new(move |exec, key, input| {
            let rt = &exec.runtime;
            let workload = workload.clone();
            let run = move |ctx, input: I| {
                let workload = workload.clone();
                async move { workload.run(ctx, input).await }
            };
            let Some((limit, copy)) = exec.retries else {
                return match exec.timeout {
                    Some(t) => rt.submit_with_timeout(key, run, input, t),
                    None => rt.submit(key, run, input),
                };
            };
            let mut task = rt
                .task(
                    move |ctx, x: Repeat<I>| run(ctx, x.input),
                    Repeat { input, copy },
                )
                .policy(Restart::on_failure().max_retries(limit));
            if let Some(t) = exec.timeout {
                task = task.timeout(t);
            }
            task.submit(key)
        });
        Ok(Self {
            config,
            shared_limit,
            execution: Arc::new(Execution {
                runtime,
                timeout: None,
                retries: None,
            }),
            launch,
            executor: tokio::runtime::Handle::try_current().map_err(|_| ConfigError::NoRuntime)?,
            registry: Arc::new(Registry {
                book: Mutex::new(Book {
                    slots: BTreeMap::new(),
                    len: 0,
                    publishing: 0,
                    closed: false,
                }),
                stop: CancellationToken::new(),
                drained: CancellationToken::new(),
            }),
        })
    }

    /// Limits each attempt, excluding queue time, permit waits and backoff.
    /// By default there is no timeout. Zero allows one poll. Expiry drops
    /// the attempt future and does not guarantee external work has stopped.
    #[must_use]
    pub fn with_attempt_timeout(mut self, timeout: Duration) -> Self {
        Arc::make_mut(&mut self.execution).timeout = Some(timeout);
        self
    }

    /// Allows up to `limit` additional attempts per job, with Tenure's default
    /// backoff. Errors, timeouts and panics are retried. Only use this for
    /// repeatable work. The key stays reserved between attempts.
    ///
    /// The default is zero. With retries enabled, each attempt receives a
    /// clone of the original input, including the first attempt.
    ///
    /// ```
    /// use solti_runner::{Admission, Config, Runner};
    /// use solti_runtime::Context;
    /// use std::time::Duration;
    ///
    /// # #[tokio::main(flavor = "current_thread")]
    /// # async fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// let worker = Runner::new(|ctx: Context, n: u32| async move {
    ///     if ctx.attempt() < 3 { Err("offline") } else { Ok(n) }
    /// }, Config::default())?
    /// .with_attempt_timeout(Duration::from_secs(2))
    /// .with_retries(2);
    /// let job = worker.submit("key", "read", 42, Admission::Queue)?;
    /// let done = job.wait().await?;
    /// assert_eq!(done.attempts, 3);
    /// assert_eq!(done.result.as_ref().ok(), Some(&42));
    /// worker.shutdown().await;
    /// # Ok(()) }
    /// ```
    #[must_use]
    pub fn with_retries(mut self, limit: u32) -> Self
    where
        I: Clone,
    {
        Arc::make_mut(&mut self.execution).retries = (limit != 0).then_some((limit, I::clone));
        self
    }

    /// Routes records from subsequent jobs to the application sink.
    #[must_use]
    pub fn with_output(mut self, output: impl solti_runtime::OutputSink) -> Self {
        let exec = Arc::make_mut(&mut self.execution);
        exec.runtime = exec.runtime.clone().with_output(output);
        self
    }

    /// Submits a job without waiting for the key. One bounded driver per admitted job.
    ///
    /// # Errors
    /// Returns [`Error::Busy`], [`Error::Full`] or [`Error::Closed`].
    pub fn submit(
        &self,
        key: impl Into<String>,
        name: impl Into<String>,
        input: I,
        admission: Admission,
    ) -> Result<Job<T, E>, Error> {
        let key = key.into();
        let name = name.into();
        let created_at = SystemTime::now();
        // Attaching a child locks the cancellation tree. Keep that outside the queue lock.
        let stop = self.registry.stop.child_token();
        let (key, job) = {
            let mut book = self.registry.lock();
            if book.closed {
                return Err(Error::Closed);
            }
            // A compatible join is still allowed at either capacity limit.
            let full = book.len >= self.config.capacity;
            let slot = book.slots.entry(key);
            if let Entry::Occupied(entry) = &slot {
                let queue = entry.get();
                if admission == Admission::Reject {
                    return Err(Error::Busy);
                }
                if let Admission::Join(ref identity) = admission
                    && let Some(existing) = queue
                        .iter()
                        .find(|j| j.0.join.as_ref() == Some(identity) && !j.0.stop.is_cancelled())
                {
                    return Ok(existing.clone());
                }
                if queue.len() >= self.config.per_key {
                    return Err(Error::Full);
                }
            }
            if full {
                return Err(Error::Full);
            }
            // Only jobs behind an existing owner need a handoff signal.
            let job = Job(Arc::new(Shared {
                name,
                created_at,
                turn: matches!(slot, Entry::Occupied(_)).then(CancellationToken::new),
                stop,
                done: CancellationToken::new(),
                result: OnceLock::new(),
                join: match admission {
                    Admission::Join(identity) => Some(identity),
                    _ => None,
                },
            }));
            let task_key = Key::from(slot.key().as_str());
            slot.or_default().push_back(job.clone());
            book.len += 1;
            (task_key, job)
        };
        let reservation = Reservation {
            key,
            job: job.clone(),
            registry: self.registry.clone(),
        };
        let execution = self.execution.clone();
        let launch = self.launch.clone();
        let grace = self.config.grace;
        let driver = async move {
            let result = reservation.drive(&execution, &*launch, input, grace).await;
            let _ = reservation.job.0.result.set(result);
        };
        #[cfg(feature = "tracing")]
        let driver = tracing::Instrument::in_current_span(driver);
        self.executor.spawn(driver);
        Ok(job)
    }

    /// Lists jobs in key and FIFO order.
    pub fn active(&self) -> Vec<Active> {
        self.registry
            .lock()
            .slots
            .iter()
            .flat_map(|(key, queue)| {
                queue.iter().enumerate().map(move |(index, j)| Active {
                    key: key.clone(),
                    name: j.name().into(),
                    created_at: j.0.created_at,
                    phase: if index == 0 {
                        Phase::Running
                    } else {
                        Phase::Queued
                    },
                })
            })
            .collect()
    }

    /// Returns the runtime event cursor for jobs that reached an attempt slot.
    pub fn subscribe(
        &self,
    ) -> (
        solti_runtime::observe::Snapshot,
        solti_runtime::observe::Events,
    ) {
        self.execution.runtime.supervisor().subscribe()
    }

    /// Prevents new submissions, cancels waiting and running work, and drains completions.
    ///
    /// Jobs stopped before dispatch return [`Error::Cancelled`]. After dispatch,
    /// Tenure records the first stop request it accepts. Both the driver's
    /// cancellation (`Requested`) and supervisor shutdown (`Shutdown`) can win
    /// during this call. Later requests may shorten grace without changing the
    /// reason. The reason alone cannot identify a [`Job::cancel`] call.
    pub async fn shutdown(&self) {
        self.registry.close();
        self.execution.runtime.shutdown(self.config.grace).await;
        solti_runtime::tenure::wait_isolated(self.registry.drained.cancelled()).await;
    }
}
