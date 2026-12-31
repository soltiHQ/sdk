//! One owner serializes admission, durable intent and receipts. The runtime
//! owns attempts. A completion is observed exactly once via its handle.

use std::collections::{BTreeMap, BTreeSet};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::pin::Pin;
use std::sync::{Arc, OnceLock};

use futures_util::{FutureExt, StreamExt, stream::FuturesUnordered};
use serde_json::Value;
use solti_runtime::{
    AttemptError, CancelResult, Completion, Context, Control, RegisterCleanup, Runtime, TaskError,
};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, watch};
use tokio::time::{MissedTickBehavior, interval};

use crate::catalog::{Job, Resource};
use crate::error::JobError;
use crate::store::{Changes, Record};
use crate::{Access, CommandSummary, Receipt};
use crate::{
    AgentError, Catalog, Checkpoint, Exit, Failure, Limits, Message, Phase, Reply, Request, Status,
    Store, StoreError,
};

// Store futures may panic either during construction or while being polled.
// Treat this like unconfirmed persistence and follow the normal drain path.
async fn storage_operation<T>(
    operation: &str,
    limit: std::time::Duration,
    future: impl Future<Output = Result<T, StoreError>>,
) -> Result<T, AgentError> {
    let bounded = async {
        tokio::time::timeout(limit, future).await.map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!("store {operation} timed out"),
            )
        })?
    };
    match AssertUnwindSafe(bounded).catch_unwind().await {
        Ok(result) => result.map_err(|error| AgentError::Storage(error.into())),
        Err(payload) => {
            // A custom panic payload can panic in its destructor as well.
            if let Err(nested) = catch_unwind(AssertUnwindSafe(|| drop(payload))) {
                std::mem::forget(nested);
            }
            let error: StoreError = format!("store {operation} panicked").into();
            Err(AgentError::Storage(error.into()))
        }
    }
}

struct Attempt {
    evicted_input: Option<Value>,
    job: Job,
    slots: Arc<Semaphore>,
    owners: watch::Sender<bool>,
}

async fn run(ctx: Context, attempt: Attempt) -> Result<Value, JobError> {
    // Free the old JSON off the admission path, before waiting for a slot.
    drop(attempt.evicted_input);
    // Tenure releases its permit when a handler is dropped. A previous
    // attempt may still own an agent slot while its adapters clean up.
    let Some(Ok(permit)) = ctx.run_until_cancelled(attempt.slots.acquire_owned()).await else {
        return Err(JobError::Cancelled);
    };
    if ctx.is_cancelled() {
        return Err(JobError::Cancelled);
    }
    let cleanup = cleanup_scope(permit, attempt.owners);
    attempt
        .job
        .execute(ctx.with_cleanup(Arc::downgrade(&cleanup)))
        .await
}

// Dropping the handler closes the stop channel, including for an adapter
// running in another task with a cloned Context. The owner holds the reverse
// channel until its slot is released. Failure survives later successful drops.
fn cleanup_scope(
    permit: OwnedSemaphorePermit,
    owners: watch::Sender<bool>,
) -> Arc<RegisterCleanup> {
    let slot = Arc::new((permit, owners));
    let stop = OnceLock::new();
    Arc::new(move || {
        let slot = slot.clone();
        let mut stopped = stop.get_or_init(|| watch::Sender::new(())).subscribe();
        (
            Box::new(move |confirmed| {
                if !confirmed {
                    slot.1.send_replace(false);
                }
            }),
            Box::pin(async move {
                let _ = stopped.changed().await;
            }),
        )
    })
}

struct Active {
    revision: Option<u64>,
    // No control remains when cleanup failed. Keep the key reserved.
    control: Option<Control>,
    superseded: Option<watch::Sender<Option<Reply>>>,
}

type Finished = (Completion<Value, JobError>, bool);
type Pending = Pin<Box<dyn Future<Output = Finished> + Send + Sync>>;

pub(super) struct Controller<S> {
    catalog: Catalog,
    access: Access,
    waiters: BTreeMap<String, watch::Sender<Option<Reply>>>,
    limits: Limits,
    slots: Arc<Semaphore>,
    runtime: Runtime,
    store: S,
    state: Checkpoint,
    observed: BTreeSet<String>,
    commands: usize,
    resources: BTreeMap<String, Resource>,
    active: BTreeMap<String, Active>,
    completions: FuturesUnordered<Pending>,
}

impl<S: Store> Controller<S> {
    pub(super) async fn restore(
        catalog: Catalog,
        limits: Limits,
        slots: Arc<Semaphore>,
        runtime: Runtime,
        store: S,
        access: Access,
    ) -> Result<Self, AgentError> {
        let checkpoint =
            storage_operation("load", limits.storage_timeout, async { store.load().await }).await?;
        let recovering = checkpoint.is_some();
        let mut state = checkpoint.unwrap_or_else(Checkpoint::empty);
        let commands = state.make_mut().restore(&limits)?;
        let mut resources = BTreeMap::new();
        for (id, record) in &mut state.make_mut().records {
            if let Request::Apply { revision, .. } = &record.request {
                access.check(&record.request)?;
                let job = match catalog.prepare_resource(&record.request, limits.payload, &access) {
                    Ok(job) => job,
                    // Keep the original request and revision without scheduling it.
                    Err(AgentError::Unsupported) => continue,
                    Err(_) => return Err(AgentError::InvalidCheckpoint),
                };
                record.status = Status::new(id.clone(), Some(*revision), Phase::Running);
                resources.insert(id.clone(), job);
            }
        }
        let controller = Self {
            catalog,
            access,
            waiters: BTreeMap::new(),
            limits,
            slots,
            runtime,
            store,
            state,
            observed: BTreeSet::new(),
            commands,
            resources,
            active: BTreeMap::new(),
            completions: FuturesUnordered::new(),
        };
        if recovering {
            controller.save().await?;
        }
        Ok(controller)
    }

    async fn save(&self) -> Exit {
        storage_operation("save", self.limits.storage_timeout, async {
            self.store.save(&self.state).await
        })
        .await
    }

    async fn save_changes(&mut self, id: &str, evicted: Option<&str>) -> Exit {
        let changes = Changes {
            id,
            evicted,
            observed: &self.observed,
        };
        storage_operation("save", self.limits.storage_timeout, async {
            self.store.save_changes(&self.state, changes).await
        })
        .await?;
        self.observed.clear();
        Ok(())
    }

    pub(super) async fn run(
        mut self,
        mut inbox: mpsc::Receiver<Message>,
        stop: watch::Receiver<bool>,
    ) -> Exit {
        let result = self.serve(&mut inbox, stop).await;
        inbox.close();
        drop(inbox);
        self.runtime.shutdown(self.limits.grace).await;
        // A failed save left an unconfirmed mutation in memory. Never flush it
        // on shutdown or allow any further work against it.
        if let Err(error) = result {
            while self.completions.next().await.is_some() {}
            self.fail_waiters(&error);
            return Err(error);
        }
        while let Some(done) = self.completions.next().await {
            self.complete(done, true)?;
        }
        // A restored target or a revision waiting for its prior owner may
        // never have launched. Shutdown cancelled that pending convergence,
        // not the durable desired state; the next startup must retry it.
        for id in self.resources.keys() {
            let status = &mut self
                .state
                .make_mut()
                .records
                .get_mut(id)
                .ok_or(AgentError::Runtime)?
                .status;
            if status.phase == Phase::Running {
                status.phase = Phase::Cancelled;
                status.stop_requested = true;
            }
        }
        if let Err(error) = self.save().await {
            self.fail_waiters(&error);
            return Err(error);
        }
        for (id, sender) in std::mem::take(&mut self.waiters) {
            let reply = self.status(&id).and_then(|status| {
                if status.is_settled() {
                    Ok(status)
                } else {
                    Err(AgentError::Closed)
                }
            });
            sender.send_replace(Some(reply));
        }
        if !self.active.is_empty() {
            return Err(AgentError::Cleanup);
        }
        Ok(())
    }

    fn fail_waiters(&mut self, error: &AgentError) {
        for sender in self
            .active
            .values_mut()
            .filter_map(|a| a.superseded.take())
            .chain(std::mem::take(&mut self.waiters).into_values())
        {
            sender.send_replace(Some(Err(error.clone())));
        }
    }

    fn receipt(&mut self, status: Status, wait: bool) -> Receipt {
        // A published observation can coexist with an active recheck.
        if !wait || !self.active.contains_key(&status.id) {
            return Receipt::Snapshot(status);
        }
        let sender = self
            .waiters
            .entry(status.id)
            .or_insert_with(|| watch::Sender::new(None));
        Receipt::Pending(sender.subscribe())
    }

    async fn serve(
        &mut self,
        inbox: &mut mpsc::Receiver<Message>,
        mut stop: watch::Receiver<bool>,
    ) -> Exit {
        // Consume the immediate tick explicitly so a newly accepted resource
        // cannot run twice before its first scheduled pass.
        let mut checks = interval(self.limits.interval);
        checks.tick().await;
        if *stop.borrow() || stop.has_changed().is_err() {
            return Ok(());
        }
        self.reconcile()?;
        checks.set_missed_tick_behavior(MissedTickBehavior::Skip);
        loop {
            if *stop.borrow() {
                return Ok(());
            }
            tokio::select! {
                _ = stop.changed() => return Ok(()),
                Some(done) = self.completions.next(), if !self.completions.is_empty() => {
                    let id = done.0.key.as_str().to_owned();
                    if self.complete(done, *stop.borrow())? {
                        self.save_changes(&id, None).await?;
                    }
                    // Publish once per pass after durable command completion.
                    // A late completion may instead have launched a successor.
                    if self.waiters.contains_key(&id) {
                        let status = self.status(&id)?;
                        if status.is_settled() && let Some(sender) = self.waiters.remove(&id) {
                            sender.send_replace(Some(Ok(status)));
                        }
                    }
                }
                _ = checks.tick() => {
                    if *stop.borrow() { return Ok(()); }
                    self.reconcile()?;
                }
                message = inbox.recv() => {
                    let Some(message) = message else { return Ok(()) };
                    // A ready inbox can win the select concurrently with
                    // shutdown. Check admission at the point of dispatch.
                    if *stop.borrow() { return Ok(()); }
                    match message {
                        Message::Commands(tx) => {
                            let _ = tx.send(self.commands());
                        }
                        Message::Dispatch { request, wait, reply: tx } => {
                            let reply = self.dispatch(request).await;
                            if let Err(error @ (AgentError::Storage(_) | AgentError::Runtime)) = reply {
                                let _ = tx.send(Err(error.clone()));
                                return Err(error);
                            }
                            let _ = tx.send(reply.map(|status| self.receipt(status, wait)));
                        }
                    }
                }
            }
        }
    }

    fn commands(&self) -> Vec<CommandSummary> {
        let mut visible = Vec::new();
        for (id, record) in &self.state.0.records {
            if !matches!(record.request, Request::Run { .. }) {
                continue;
            }
            let query = Request::Status { id: id.clone() };
            if self.access.check(&query).is_ok()
                && let Request::Status { id } = query
            {
                visible.push(CommandSummary {
                    cleanup_failed: false,
                    id,
                    phase: record.status.phase,
                    stop_requested: record.status.stop_requested,
                });
            }
        }
        // Both maps use ID order. Look up only failures in the authorized list.
        for (id, active) in &self.active {
            if active.control.is_none()
                && let Ok(i) = visible.binary_search_by(|entry| entry.id.cmp(id))
            {
                visible[i].cleanup_failed = true;
            }
        }
        visible
    }

    fn status(&self, id: &str) -> Reply {
        let record = self.state.0.records.get(id).ok_or(AgentError::NotFound)?;
        self.record_status(record)
    }

    fn record_status(&self, record: &Record) -> Reply {
        let id = record.status.id.as_str();
        // A retained Apply without a job was unsupported at startup. Never
        // return an old observation or subscribe a waiter to a missing job.
        if let Request::Apply {
            operation,
            version,
            revision,
            ..
        } = &record.request
            && !self.resources.contains_key(id)
        {
            return Err(AgentError::UnsupportedResource {
                id: id.to_owned(),
                operation: operation.clone(),
                version: *version,
                revision: *revision,
            });
        }
        Ok(record.status.clone())
    }

    async fn dispatch(&mut self, request: Request) -> Reply {
        self.access.check(&request)?;
        let id = request.id();
        if self.active.get(id).is_some_and(|a| a.control.is_none()) {
            return Err(AgentError::Cleanup);
        }
        let known = self.state.0.records.get(id);
        if let Some(record) = known
            && record.request == request
        {
            return self.record_status(record);
        }
        match request {
            Request::Status { .. } => self.record_status(known.ok_or(AgentError::NotFound)?),
            Request::Cancel { .. } => {
                let old = known.ok_or(AgentError::NotFound)?;
                if old.status.revision.is_some() {
                    return Err(AgentError::Conflict);
                }
                if let Some(control) = self.active.get(id).and_then(|a| a.control.as_ref())
                    && control.cancel(self.limits.grace) == CancelResult::Accepted
                {
                    let record = self
                        .state
                        .make_mut()
                        .records
                        .get_mut(id)
                        .ok_or(AgentError::Runtime)?;
                    record.status.phase = Phase::Stopping;
                    record.status.stop_requested = true;
                    self.save_changes(id, None).await?;
                }
                self.status(id)
            }
            Request::Run { .. } => {
                if known.is_some() {
                    return Err(AgentError::Conflict);
                }
                self.command(id.to_owned(), request).await
            }
            Request::Apply { revision, .. } | Request::Remove { revision, .. } => {
                if let Some(old) = known {
                    let current = old.status.revision.ok_or(AgentError::Conflict)?;
                    if revision < current {
                        return Err(AgentError::Stale);
                    }
                    if revision == current {
                        return Err(AgentError::Conflict);
                    }
                } else if self.state.0.records.len() - self.commands >= self.limits.resources {
                    return Err(AgentError::Capacity);
                }
                self.set_desired(id.to_owned(), request, revision).await
            }
        }
    }

    async fn command(&mut self, id: String, request: Request) -> Reply {
        let job = self
            .catalog
            .prepare(&request, self.limits.payload, &self.access)?;
        let mut evicted = None;
        let evicted_input = if self.commands >= self.limits.commands {
            let state = self.state.make_mut();
            let oldest = state.completed.pop_front().ok_or(AgentError::Capacity)?;
            // Limit deferred drops to the attempt budget, even with a full queue.
            let removed = state.records.remove(&oldest).ok_or(AgentError::Runtime)?;
            evicted = Some(oldest);
            match removed.request {
                Request::Run { input, .. } if self.active.len() < self.limits.attempts => {
                    Some(input)
                }
                _ => None,
            }
        } else {
            self.commands += 1;
            None
        };
        let status = Status::new(id.clone(), None, Phase::Running);
        self.state.make_mut().records.insert(
            id.clone(),
            Record {
                request,
                status: status.clone(),
            },
        );
        self.save_changes(&id, evicted.as_deref()).await?;
        self.launch(id, job, evicted_input)?;
        Ok(status)
    }

    async fn set_desired(&mut self, id: String, request: Request, revision: u64) -> Reply {
        let phase = if matches!(request, Request::Apply { .. }) {
            let job = self
                .catalog
                .prepare_resource(&request, self.limits.payload, &self.access)?;
            self.resources.insert(id.clone(), job);
            Phase::Running
        } else {
            self.resources.remove(&id);
            if self.active.contains_key(&id) {
                Phase::Stopping
            } else {
                Phase::Removed
            }
        };
        let status = Status::new(id.clone(), Some(revision), phase);
        let previous = self.state.make_mut().records.insert(
            id.clone(),
            Record {
                request,
                status: status.clone(),
            },
        );
        self.save_changes(&id, None).await?;
        if let Some(active) = self.active.get_mut(&id) {
            // Only the revision that actually ran can have external owners.
            if let Some(sender) = self.waiters.remove(&id) {
                if previous.and_then(|r| r.status.revision) == active.revision {
                    active.superseded = Some(sender);
                } else {
                    sender.send_replace(Some(Err(AgentError::Stale)));
                }
            }
            if let Some(control) = &active.control {
                let _ = control.cancel(self.limits.grace);
            }
        } else if let Some(job) = self.resources.get(&id) {
            self.launch(id, job.attempt(), None)?;
        }
        Ok(status)
    }

    fn launch(&mut self, id: String, job: Job, evicted_input: Option<Value>) -> Exit {
        let (tx, mut owners) = watch::channel(true);
        let attempt = Attempt {
            evicted_input,
            job,
            slots: self.slots.clone(),
            owners: tx,
        };
        let handle = self
            .runtime
            .submit(id.clone(), run, attempt)
            .map_err(|_| AgentError::Runtime)?;
        // New revisions and restored resources already start in Running.
        // A periodic check keeps this revision's last completed observation.
        let revision = self
            .state
            .0
            .records
            .get(&id)
            .ok_or(AgentError::Runtime)?
            .status
            .revision;
        self.active.insert(
            id,
            Active {
                revision,
                control: Some(handle.control()),
                superseded: None,
            },
        );
        self.completions.push(Box::pin(async move {
            let done = handle.await;
            while owners.changed().await.is_ok() {}
            let confirmed = *owners.borrow();
            (done, confirmed)
        }));
        Ok(())
    }

    fn reconcile(&mut self) -> Exit {
        let idle: Vec<_> = self
            .resources
            .iter()
            .filter(|(id, _)| !self.active.contains_key(*id))
            .map(|(id, job)| (id.clone(), job.attempt()))
            .collect();
        for (id, job) in idle {
            self.launch(id, job, None)?;
        }
        Ok(())
    }

    /// Command terminals need a durable save. Resource observations are
    /// transient and rechecked on startup, including after a clean shutdown.
    fn complete(&mut self, (done, confirmed): Finished, closing: bool) -> Result<bool, AgentError> {
        let id = done.key.as_str().to_owned();
        let mut active = self.active.remove(&id).ok_or(AgentError::Runtime)?;
        if let Some(sender) = active.superseded.take() {
            let error = if confirmed {
                AgentError::Stale
            } else {
                AgentError::Cleanup
            };
            sender.send_replace(Some(Err(error)));
        }
        if !confirmed {
            if let Some(sender) = self.waiters.remove(&id) {
                sender.send_replace(Some(Err(AgentError::Cleanup)));
            }
            active.control = None;
            self.active.insert(id, active);
            return Ok(false);
        }
        let state = self.state.make_mut();
        let record = state.records.get_mut(&id).ok_or(AgentError::Runtime)?;
        if active.revision != record.status.revision {
            if let Some(job) = self.resources.get(&id) {
                if !closing {
                    self.launch(id, job.attempt(), None)?;
                }
            } else {
                record.status.phase = Phase::Removed;
                self.observed.insert(id);
            }
            return Ok(false);
        }
        let command = active.revision.is_none();
        if command {
            state.completed.push_back(id);
        } else {
            // Observations ride along on the next durable mutation.
            self.observed.insert(id);
        }
        let status = &mut record.status;
        status.output = None;
        status.failure = None;
        status.application_code = None;
        status.stop_requested = done.stop_reason.is_some();
        status.phase = match done.result {
            Ok(value) => {
                status.output = Some(value);
                if command {
                    Phase::Succeeded
                } else {
                    Phase::Ready
                }
            }
            Err(TaskError::Cancelled { .. }) => Phase::Cancelled,
            Err(TaskError::Interrupted) => Phase::Interrupted,
            Err(error) => failed(status, error),
        };
        Ok(command)
    }
}

fn failed(status: &mut Status, error: TaskError<JobError>) -> Phase {
    let reason = match error {
        TaskError::Failed {
            error: AttemptError::Task { error, .. },
            ..
        } => error,
        TaskError::Failed {
            error: AttemptError::Panicked { .. },
            ..
        } => Failure::Panicked.into(),
        _ => Failure::Runtime.into(),
    };
    status.failure = Some(match reason {
        JobError::Failure(failure) => failure,
        JobError::Code(code) => {
            status.application_code = Some(code);
            Failure::Application
        }
        JobError::Cancelled if status.stop_requested => return Phase::Cancelled,
        JobError::Cancelled => Failure::Application,
    });
    Phase::Failed
}
