//! Typed operations behind a bounded, transport-independent agent.
//!
//! [Register](Catalog) local workloads with an operation name and version.
//! A [command](Request::Run) runs at most once per retained ID. A
//! [resource](Request::Apply) runs again periodically and on revision changes.
//! Resource workloads should compare, apply and verify on every invocation.
//! Use the runtime directly for typed results and application errors.
//!
//! ```
//! use solti_agent::{Agent, Catalog, Phase, Request};
//! use solti_runtime::Context;
//! use serde_json::json;
//!
//! # #[tokio::main(flavor = "current_thread")]
//! # async fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let mut catalog = Catalog::new();
//! catalog.command("square", 1, |_ctx: Context, n: u32| async move {
//!     Ok::<_, ()>(u64::from(n).pow(2))
//! })?.attempt_timeout(std::time::Duration::from_secs(2))?;
//! let agent = Agent::builder(catalog).build().await?;
//! let done = agent.dispatch_and_wait(Request::run("job-9", "square", 1, 12)?).await?;
//! assert_eq!(done.phase, Phase::Succeeded);
//! assert_eq!(done.output, Some(json!(144)));
//! agent.shutdown().await?;
//! # Ok(())
//! # }
//! ```
//!
//! # Delivery and retention
//!
//! An acknowledgment means the agent accepted the request. Query
//! [status](Request::Status) for execution results. Repeating an identical
//! request returns its current status. Deduplication ends on command eviction.
//! An optional [store](Store) records intent **before** scheduling work.
//! After recovery, incomplete commands become [interrupted](Phase::Interrupted).
//! Their side effects may exist. Decide how to recover them in the application.
//! Saved resources resume when their operation and version are registered.
//! Other targets retain their revision and report [`AgentError::UnsupportedResource`].
//!
//! Request inputs and handler outputs cross the trust boundary and can enter
//! the checkpoint. Store secret references in these fields. Authorize callers,
//! enforce transport size limits and protect the backend in the application.

mod access;
mod catalog;
mod controller;
mod error;
mod payload;
#[cfg(feature = "schema")]
mod schema;
mod store;

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use solti_runtime::tenure::wait_isolated;
use solti_runtime::{Config, Output, OutputSink, Runtime, observe};
use tokio::sync::{Semaphore, mpsc, oneshot, watch};

use access::Access;
pub use access::Authorizer;
pub use catalog::{Catalog, RegisteredOperation};
pub use error::{AgentError, HandlerError, InputError};
pub use solti_model::{
    AgentId, ApplicationCode, Capability, CommandId, Failure, Kind, ModelError, Operation, Phase,
    Request, ResourceId, Revision, Status, Version,
};
pub use store::{
    Changes, Checkpoint, CheckpointIndex, Memory, Record as CheckpointRecord, Store, StoreError,
};

type Reply = Result<Status, AgentError>;
enum Message {
    Dispatch {
        request: Request,
        wait: bool,
        reply: oneshot::Sender<Result<Receipt, AgentError>>,
    },
    Commands(oneshot::Sender<Vec<CommandSummary>>),
}

/// Retained command metadata from [`Agent::commands`], without input or output.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandSummary {
    /// Command identity, suitable for [`Agent::status`].
    pub id: String,
    /// Last recorded phase.
    pub phase: Phase,
    /// Whether a stop request was accepted, independent of the final phase.
    pub stop_requested: bool,
    /// Cleanup could not be confirmed. This ID is blocked until restart.
    /// The recorded [phase](Self::phase) can still be [`Phase::Running`].
    pub cleanup_failed: bool,
}

enum Receipt {
    Snapshot(Status),
    Pending(watch::Receiver<Option<Reply>>),
}
type Exit = Result<(), AgentError>;

/// Cloneable client for a single local controller.
/// Dropping all clients initiates shutdown. Await [shutdown](Self::shutdown)
/// while the Tokio runtime is alive to observe the drain and final save.
#[derive(Clone)]
pub struct Agent {
    requests: mpsc::Sender<Message>,
    stop: watch::Sender<bool>,
    exit: watch::Receiver<Option<Exit>>,
    capabilities: Arc<[Capability]>,
    runtime: Runtime,
    slots: Arc<Semaphore>,
    payload_limit: usize,
}

impl fmt::Debug for Agent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Agent")
            .field("capabilities", &self.capabilities)
            .field("closed", &self.requests.is_closed())
            .finish_non_exhaustive()
    }
}

impl Agent {
    /// Starts configuring an agent with in-memory state.
    pub fn builder(catalog: Catalog) -> AgentBuilder {
        AgentBuilder {
            catalog,
            store: Memory,
            limits: Limits::default(),
            output: Output::default(),
            access: Access::default(),
        }
    }

    /// Whether the controller is open and the inbox currently has capacity.
    /// This snapshot reserves no slot and says nothing about handler health.
    pub fn is_ready(&self) -> bool {
        !*self.stop.borrow() && !self.requests.is_closed() && self.requests.capacity() > 0
    }

    /// Whether all [attempt slots](AgentBuilder::max_concurrent_attempts) are occupied.
    ///
    /// Includes managed cleanup after a handler exits. Queued work does not count.
    /// A saturated agent can still be [ready](Self::is_ready) to accept requests,
    /// including status queries and cancellations.
    pub fn is_saturated(&self) -> bool {
        self.slots.available_permits() == 0
    }

    /// Sample runtime submissions and agent saturation for Podium heartbeats.
    #[doc(hidden)]
    pub fn submission_load(&self) -> (usize, bool) {
        (self.snapshot().submissions.len(), self.is_saturated())
    }

    /// Registered operations in stable name and version order.
    pub fn capabilities(&self) -> &[Capability] {
        &self.capabilities
    }

    /// A runtime [snapshot](Self::snapshot) and a cursor immediately after it.
    /// Runtime durations include waiting for cleanup slots. An operation timeout
    /// appears as a failed task here and [`Failure::Timeout`] in the agent status.
    pub fn subscribe(&self) -> (observe::Snapshot, observe::Events) {
        self.runtime.supervisor().subscribe()
    }

    /// Snapshot of runtime submissions. A running submission may still be
    /// waiting for an agent slot. Managed cleanup can outlive its submission.
    /// Use [`is_saturated`](Self::is_saturated) to check the agent limit.
    pub fn snapshot(&self) -> observe::Snapshot {
        self.runtime.supervisor().snapshot()
    }

    /// Lists active and completed commands still retained, in ascending ID order.
    ///
    /// The controller checks [`Request::Status`] access for each command and
    /// omits denied IDs. Resources are excluded. This is a point-in-time view
    /// of retained records. Check [`CommandSummary::cleanup_failed`] before
    /// interpreting the recorded phase.
    /// A later [`Self::status`] can report [`AgentError::Cleanup`] or eviction.
    ///
    /// To discover [`Phase::Interrupted`] commands after recovery, call this
    /// before accepting new commands that could evict them.
    ///
    /// # Errors
    /// Returns [`AgentError::Busy`] for a full inbox or the controller's
    /// shutdown or failure error when it is closed.
    pub async fn commands(&self) -> Result<Vec<CommandSummary>, AgentError> {
        let (tx, rx) = oneshot::channel();
        self.enqueue(Message::Commands(tx))?;
        wait_isolated(rx).await.map_err(|_| self.closed())
    }

    /// Enqueues one request and awaits its receipt, independently of execution.
    /// Dropping this future after enqueueing leaves the request in effect.
    ///
    /// # Errors
    ///
    /// Returns [busy](AgentError::Busy) immediately if the inbox is full.
    /// Returns an [agent error](AgentError) for invalid requests, exhausted
    /// limits, shutdown, or storage failure.
    pub async fn dispatch(&self, request: Request) -> Result<Status, AgentError> {
        self.send(request, false).await
    }

    /// Read the retained status without waiting for work to finish.
    ///
    /// A new or restored resource starts in [`Phase::Running`] without a result.
    /// During a periodic recheck, the same revision keeps its last completed
    /// [`Phase::Ready`] and output or [`Phase::Failed`] and failure. The result
    /// can become stale. Use [`Self::wait_for`] to await the current pass.
    ///
    /// # Errors
    /// Returns [not found](AgentError::NotFound) for unknown or evicted IDs,
    /// [unsupported](AgentError::UnsupportedResource) for a saved resource
    /// missing from the current catalog, or a [dispatch](Self::dispatch) error.
    pub async fn status(&self, id: impl AsRef<str>) -> Result<Status, AgentError> {
        self.dispatch(Request::status(id).map_err(|_| AgentError::InvalidRequest)?)
            .await
    }

    /// Wait for the command or resource pass active when the controller
    /// handles this request, including time in the queue and managed cleanup.
    ///
    /// During a recheck this waits for a fresh result even when [`Self::status`]
    /// shows a settled result. Between passes it returns the retained status
    /// without waiting for the next scheduled check.
    ///
    /// # Errors
    /// Returns [stale](AgentError::Stale) if a newer revision supersedes the
    /// observed pass. Other errors match [status](Self::status).
    pub async fn wait_for(&self, id: impl AsRef<str>) -> Result<Status, AgentError> {
        self.dispatch_and_wait(Request::status(id).map_err(|_| AgentError::InvalidRequest)?)
            .await
    }

    /// Bind a completion observer **during** admission. Even a command evicted
    /// before the caller wakes retains its result for that observer. Dropping
    /// the future after admission detaches the observer. To stop work explicitly,
    /// dispatch a cancellation or removal.
    ///
    /// The agent waits for process and container cleanup registered through
    /// the attempt context. This can take longer than the attempt timeout or
    /// cancellation grace. Other IDs can start if another attempt slot is free.
    /// The agent saves a command's terminal status before returning it to waiters.
    ///
    /// # Errors
    /// Propagates [dispatch](Self::dispatch) errors and returns
    /// [stale](AgentError::Stale) on superseding resource revisions.
    /// [Unconfirmed cleanup](AgentError::Cleanup) blocks this ID for the
    /// lifetime of this agent.
    pub async fn dispatch_and_wait(&self, request: Request) -> Result<Status, AgentError> {
        self.send(request, true).await
    }

    fn enqueue(&self, message: Message) -> Result<(), AgentError> {
        if *self.stop.borrow() {
            return Err(self.closed());
        }
        if let Message::Dispatch { request, .. } = &message {
            payload::validate(request, self.payload_limit)?;
        }
        self.requests
            .try_send(message)
            .map_err(|error| match error {
                mpsc::error::TrySendError::Full(_) => AgentError::Busy,
                mpsc::error::TrySendError::Closed(_) => self.closed(),
            })
    }

    async fn send(&self, request: Request, wait: bool) -> Reply {
        let (tx, rx) = oneshot::channel();
        self.enqueue(Message::Dispatch {
            request,
            wait,
            reply: tx,
        })?;
        match wait_isolated(rx).await.map_err(|_| self.closed())?? {
            Receipt::Snapshot(status) => Ok(status),
            Receipt::Pending(mut done) => {
                wait_isolated(done.changed())
                    .await
                    .map_err(|_| self.closed())?;
                done.borrow_and_update()
                    .clone()
                    .ok_or_else(|| self.closed())?
            }
        }
    }

    fn closed(&self) -> AgentError {
        self.exit
            .borrow()
            .as_ref()
            .and_then(|result| result.as_ref().err())
            .cloned()
            .unwrap_or(AgentError::Closed)
    }

    /// Signals shutdown, stops admission, cancels work, and waits for a final save.
    /// Concurrent callers can await the same shutdown. Requests that the
    /// controller already admitted can finish. Queued, unadmitted requests
    /// receive [closed](AgentError::Closed).
    /// Each save has its own [deadline](AgentBuilder::storage_timeout).
    /// Waiting for active work and external cleanup can take longer.
    ///
    /// # Errors
    ///
    /// Returns an error if the controller failed, managed cleanup could not
    /// be confirmed or the final save did not complete.
    pub async fn shutdown(&self) -> Result<(), AgentError> {
        self.stop.send_replace(true);
        self.wait().await
    }

    /// Waits for the controller to stop without initiating shutdown.
    /// Use alongside an idle transport to detect asynchronous storage failures.
    /// Dropping this future leaves the controller running.
    ///
    /// # Errors
    ///
    /// Returns the controller failure, or [closed](AgentError::Closed) if the
    /// controller disappeared before publishing a result.
    pub async fn wait(&self) -> Result<(), AgentError> {
        let mut exit = self.exit.clone();
        let status = wait_isolated(exit.wait_for(Option::is_some))
            .await
            .map_err(|_| AgentError::Closed)?;
        status.clone().unwrap_or(Err(AgentError::Closed))
    }
}

#[derive(Clone, Debug)]
struct Limits {
    commands: usize,
    resources: usize,
    attempts: usize,
    queue: usize,
    payload: usize,
    interval: Duration,
    storage_timeout: Duration,
    grace: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            commands: 256,
            resources: 256,
            attempts: 32,
            queue: 64,
            payload: 64 * 1024,
            interval: Duration::from_secs(30),
            storage_timeout: Duration::from_secs(30),
            grace: Duration::from_secs(5),
        }
    }
}

/// Tuning for admission, execution, cancellation and persistence.
pub struct AgentBuilder<S = Memory> {
    catalog: Catalog,
    store: S,
    limits: Limits,
    output: Output,
    access: Access,
}

impl<S> fmt::Debug for AgentBuilder<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AgentBuilder")
            .field("catalog", &self.catalog)
            .field("limits", &self.limits)
            .finish_non_exhaustive()
    }
}

impl<S: Store> AgentBuilder<S> {
    /// Replaces the default volatile store with a single-writer backend.
    pub fn store<B: Store>(self, store: B) -> AgentBuilder<B> {
        AgentBuilder {
            catalog: self.catalog,
            store,
            limits: self.limits,
            output: self.output,
            access: self.access,
        }
    }

    /// Apply host authorization on top of the explicit operation catalog.
    /// Without an additional policy all callers of this agent are trusted to
    /// use registered operations and view their results. A panic denies access.
    pub fn authorize(mut self, policy: impl Authorizer) -> Self {
        self.access = Access(Some(Arc::new(policy)));
        self
    }

    /// Connects runtime output from every handler to the supplied sink.
    pub fn output(mut self, output: impl OutputSink) -> Self {
        self.output = Output::new(output);
        self
    }

    /// Bounds active and retained commands together (default 256).
    /// A new command can evict the oldest completed command. Eviction ends
    /// deduplication immediately. The new attempt may hold the old JSON input
    /// until it starts or is dropped. The [attempt limit](Self::max_concurrent_attempts)
    /// also bounds the number of inputs awaiting release.
    pub fn max_commands(mut self, count: usize) -> Self {
        self.limits.commands = count;
        self
    }

    /// Bounds resource identities, including removal tombstones (default 256).
    /// Reuse the resource ID with a strictly newer revision when recreating.
    pub fn max_resources(mut self, count: usize) -> Self {
        self.limits.resources = count;
        self
    }

    /// Bounds simultaneous attempts across both kinds (default 32).
    /// An attempt holds its slot until the handler and all registered process
    /// and container owners finish, even after timeout or cancellation.
    pub fn max_concurrent_attempts(mut self, count: usize) -> Self {
        self.limits.attempts = count;
        self
    }

    /// Maximum number of requests waiting for the controller (default 64).
    pub fn queue_capacity(mut self, count: usize) -> Self {
        self.limits.queue = count;
        self
    }

    /// Bounds individual JSON inputs and outputs in compact bytes (default 64 KiB).
    /// Inputs and outputs can nest up to 64 arrays or objects.
    /// Handler integer results must fit `i64::MIN..=u64::MAX`.
    /// Use decimal strings for larger integers.
    pub fn payload_limit(mut self, bytes: usize) -> Self {
        self.limits.payload = bytes;
        self
    }

    /// Time between periodic passes over idle resources (default 30 seconds).
    pub fn reconcile_interval(mut self, interval: Duration) -> Self {
        self.limits.interval = interval;
        self
    }

    /// Sets a separate deadline for each [`Store::load`], [`Store::save`] and
    /// [`Store::save_changes`] call, including recovery and the final save.
    /// The default is 30 seconds.
    /// [`Self::build`] rejects zero and durations outside the clock's range.
    ///
    /// Expiry returns [`AgentError::Storage`] with a [`TimedOut`](std::io::ErrorKind::TimedOut)
    /// cause. A pending write may still commit. The store must yield to
    /// Tokio for the timeout to take effect. The limit excludes synchronous
    /// setup and handler execution. [`Agent::shutdown`] can take longer.
    pub fn storage_timeout(mut self, timeout: Duration) -> Self {
        self.limits.storage_timeout = timeout;
        self
    }

    /// Cooperative stop budget for cancel, replacement and shutdown (default 5 seconds).
    /// Registered external owners can take longer to finish cleanup.
    pub fn grace(mut self, grace: Duration) -> Self {
        self.limits.grace = grace;
        self
    }

    /// Validates limits, restores saved state and starts the controller.
    /// A saved resource with no matching handler stays idle until a newer
    /// revision replaces it or a later startup supplies the handler.
    /// Requires an entered Tokio runtime with the time driver enabled.
    ///
    /// # Errors
    ///
    /// Fails on invalid configuration, storage failure, an invalid checkpoint,
    /// a denied saved target or invalid input for a registered resource.
    pub async fn build(self) -> Result<Agent, AgentError> {
        let limits = &self.limits;
        let keys =
            limits
                .commands
                .checked_add(limits.resources)
                .ok_or(AgentError::InvalidConfig(
                    "max_commands + max_resources overflows usize",
                ))?;
        if limits.payload == 0 {
            return Err(AgentError::InvalidConfig("payload_limit must be positive"));
        }
        if limits.queue == 0 || limits.queue > Semaphore::MAX_PERMITS {
            return Err(AgentError::InvalidConfig(
                "queue_capacity must be between 1 and Semaphore::MAX_PERMITS",
            ));
        }
        let now = tokio::time::Instant::now();
        if limits.interval.is_zero() || now.checked_add(limits.interval).is_none() {
            return Err(AgentError::InvalidConfig(
                "reconcile_interval must be positive and fit the timer",
            ));
        }
        if limits.storage_timeout.is_zero() || now.checked_add(limits.storage_timeout).is_none() {
            return Err(AgentError::InvalidConfig(
                "storage_timeout must be positive and fit the timer",
            ));
        }
        let runtime = Runtime::with_config(
            Config::default()
                .with_max_keys(keys)
                .with_max_concurrent_attempts(limits.attempts),
        )?
        .with_output(self.output);
        let (requests, inbox) = mpsc::channel(limits.queue);
        let (stop, stopping) = watch::channel(false);
        let (finished, exit) = watch::channel(None);
        let agent = Agent {
            requests,
            stop,
            exit,
            runtime: runtime.clone(),
            slots: Arc::new(Semaphore::new(limits.attempts)),
            payload_limit: limits.payload,
            capabilities: self.catalog.capabilities().into(),
        };
        let controller = controller::Controller::restore(
            self.catalog,
            self.limits,
            agent.slots.clone(),
            runtime,
            self.store,
            self.access,
        )
        .await?;
        tokio::spawn(async move {
            let result = controller.run(inbox, stopping).await;
            finished.send_replace(Some(result));
        });
        Ok(agent)
    }
}
