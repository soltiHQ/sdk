//! # Control client
//!
//! [`Control`] connects one agent to Podium through three embedded core tasks.
//!
//! ```text
//! solti-control-poll    hold ─► Poll(applied pair, schemas) ─► Reconciler::apply ─► SupervisorApi
//! solti-control-report  interval ─► ReportBuffer::build ─► Report
//! solti-control-logs    interval or bytes ─► LogBuffer::take ─► split_upload ─► UploadLogs
//!
//! core state sink  ──► ReportBuffer, LogBuffer::track
//! core output sink ──► LogBuffer
//! ```
//!
//! An attempt sends at most one call. Every failed call is retryable: the
//! attempt fails with `TaskError::Fail` and taskvisor backs off. A
//! `google.rpc.RetryInfo` delay on a refused call holds the next call of the
//! same kind, at most one hour. An attempt that finds a hold waits at most one
//! minute of it and ends, so a long hold never reaches the attempt timeout.
//! Report and log flush intervals are at most one minute for the same reason.
//! A failed call logs a warning, unless its refusal holds the next call: an
//! `Unavailable` or `ResourceExhausted` with `RetryInfo` logs at debug.
//!
//! The first Poll the control plane answers, and the first after a failed
//! Poll, logs "registered with the control plane". An attempt that only waits
//! out a hold sends nothing, so it never counts.
//!
//! Report attempts send nothing before the first desired state is applied.
//! A newly applied revision is always reported; a new store or a purge of
//! orphans makes that report full. A report that is never confirmed sent goes
//! back to the buffer, even when its attempt is dropped.
//!
//! An UploadLogs request is at most 1 MiB encoded; the records cut off go
//! first in the next one.
//!
//! The tasks hold a weak reference to the supervisor, which owns them.

use std::error::Error as _;
use std::fmt::Display;
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, Instant};

use prost::Message;
use solti_core::{
    SupervisorApi, TaskOutputSinkHandle, TaskStateEvent, TaskStateSink, TaskStateSinkHandle,
};
use solti_model::{
    AgentCapabilities, BackoffPolicy, EmbeddedSpec, JitterPolicy, RestartPolicy, SchemaFingerprint,
    TaskManifest, TaskSpec, TaskWorkload,
};
use taskvisor::{TaskContext, TaskError, TaskFn, TaskRef};
use tonic::Code;
use tracing::{debug, info, warn};

use crate::client::{Client, Hold};
use crate::config::{ATTEMPT_TIMEOUT_MS, ControlConfig, MAX_ATTEMPT_WAIT_MS, store_of};
use crate::error::ControlError;
use crate::logs::{LogBuffer, split_upload};
use crate::proto::agent::{
    AgentCapabilities as ProtoAgentCapabilities, PollRequest, RunnerCapability as ProtoRunner,
    UploadLogsRequest, WorkloadType as ProtoWorkloadType,
};
use crate::reconcile::{Applied, Reconciler};
use crate::report::{MAX_RUNS, ReportBuffer};
use crate::schemas::{
    MAX_POLL_REQUEST_BYTES, POLL_REQUEST_BUDGET, POLL_REQUEST_HEADROOM_BYTES, SchemaExchange,
};
use crate::uptime::UptimeSource;

const POLL_TASK: &str = "solti-control-poll";
const REPORT_TASK: &str = "solti-control-report";
const LOGS_TASK: &str = "solti-control-logs";

/// Revision of the embedded workloads of the three tasks.
const TASK_REVISION: &str = concat!("solti-control@", env!("CARGO_PKG_VERSION"));

/// Longest part of a server hold that one attempt waits.
const HOLD_STEP: Duration = Duration::from_millis(MAX_ATTEMPT_WAIT_MS);

/// Pull client of the Podium control plane.
///
/// Create it before the supervisor, install [`Self::state_sink`] and
/// [`Self::output_sink`] in the supervisor builder, then [`Self::start`] it
/// with the built supervisor.
///
/// ```rust,no_run
/// use std::sync::Arc;
///
/// use solti_control::{Control, ControlConfig, MonotonicUptime};
/// use solti_core::SupervisorApi;
/// use solti_model::AgentId;
/// use solti_runner::RunnerRouter;
///
/// # async fn run() -> Result<(), Box<dyn std::error::Error>> {
/// let router = RunnerRouter::new();
/// let config = ControlConfig::builder(
///     AgentId::new("agent-1")?,
///     "Agent 1",
///     "https://podium.example.com",
///     router.capabilities(),
/// )
/// .build()?;
/// let control = Control::new(config, Arc::new(MonotonicUptime::new()))?;
/// let api = Arc::new(
///     SupervisorApi::builder(router)
///         .with_state_sink(control.state_sink())
///         .with_output_sink(control.output_sink())
///         .start()
///         .await?,
/// );
/// control.start(&api).await?;
/// # Ok(())
/// # }
/// ```
pub struct Control {
    config: ControlConfig,
    uptime: Arc<dyn UptimeSource>,
    client: Client,
    base: PollRequest,
    schemas: SchemaExchange,
    reports: Arc<ReportBuffer>,
    logs: Arc<LogBuffer>,
}

impl Control {
    /// Creates the client from a validated config; connects nothing.
    ///
    /// `uptime` supplies `PollRequest.uptime_seconds` on every Poll.
    ///
    /// # Errors
    ///
    /// Returns [`ControlError::InvalidConfig`] when the endpoint cannot be
    /// used: an `https` endpoint without the `tls` feature, TLS material that
    /// does not load, or a token that is not a valid header value. Returns it
    /// also when a Poll request without schemas would encode over the request
    /// budget: 256 KiB minus 1 KiB of headroom.
    pub fn new(config: ControlConfig, uptime: Arc<dyn UptimeSource>) -> Result<Self, ControlError> {
        let client = Client::new(&config)?;
        if config.token.is_some() && !client.is_secure() {
            warn!(
                event = "control.insecure_transport",
                "bearer token explicitly allowed over plaintext gRPC"
            );
        }
        let base = base_request(&config);
        let schemas = SchemaExchange::new(&config.capabilities);
        check_request_budget(&base, &schemas)?;
        Ok(Self {
            reports: ReportBuffer::new(MAX_RUNS),
            logs: LogBuffer::new(config.log_buffer_bytes),
            config,
            uptime,
            client,
            base,
            schemas,
        })
    }

    /// Returns the sink for
    /// [`SupervisorApiBuilder::with_state_sink`](solti_core::SupervisorApiBuilder::with_state_sink).
    ///
    /// It feeds reports and decides whose output is uploaded. It never blocks.
    pub fn state_sink(&self) -> TaskStateSinkHandle {
        Arc::new(StateSink {
            reports: Arc::clone(&self.reports),
            logs: Arc::clone(&self.logs),
        })
    }

    /// Returns the sink for
    /// [`SupervisorApiBuilder::with_output_sink`](solti_core::SupervisorApiBuilder::with_output_sink).
    ///
    /// It buffers the output of Podium's tasks for upload. It never blocks.
    pub fn output_sink(&self) -> TaskOutputSinkHandle {
        let sink: TaskOutputSinkHandle = self.logs.clone();
        sink
    }

    /// Creates the embedded tasks `solti-control-poll`, `solti-control-report`
    /// and `solti-control-logs` in `api`.
    ///
    /// The tasks run until the supervisor shuts down and hold only a weak
    /// reference to it.
    ///
    /// # Errors
    ///
    /// Returns [`ControlError::Core`] when the supervisor refuses a task, for
    /// example because one of these names already exists or it is shutting
    /// down. Tasks created before the refusal keep running.
    pub async fn start(self, api: &Arc<SupervisorApi>) -> Result<(), ControlError> {
        let endpoint = self.config.endpoint.clone();
        self.logs.resolve_with(api.state());
        let shared = Arc::new(Shared {
            api: Arc::downgrade(api),
            client: self.client,
            agent_id: self.config.agent_id.to_string(),
            uptime: self.uptime,
            base: self.base,
            schemas: Mutex::new(self.schemas),
            reconcile: tokio::sync::Mutex::new(Reconcile {
                reconciler: Reconciler::new(),
                applied: None,
            }),
            reports: self.reports,
            logs: self.logs,
            report_interval: Duration::from_millis(self.config.report_interval_ms),
            full_report_interval: Duration::from_millis(self.config.full_report_interval_ms),
            log_flush_interval: Duration::from_millis(self.config.log_flush_interval_ms),
            log_flush_bytes: self.config.log_flush_bytes,
            registered: AtomicBool::new(false),
            poll_hold: Hold::default(),
            report_hold: Hold::default(),
            logs_hold: Hold::default(),
        });
        let tasks = [
            (POLL_TASK, attempts(&shared, Shared::poll)),
            (REPORT_TASK, attempts(&shared, Shared::report)),
            (LOGS_TASK, attempts(&shared, Shared::logs)),
        ];
        for (name, task) in tasks {
            api.create_embedded_task(manifest(name)?, task).await?;
        }
        info!(event = "control.started", %endpoint, "control-plane client started");
        Ok(())
    }
}

/// Composite core state sink: reports, and the output filter of [`LogBuffer`].
struct StateSink {
    reports: Arc<ReportBuffer>,
    logs: Arc<LogBuffer>,
}

impl TaskStateSink for StateSink {
    fn on_event(&self, event: &TaskStateEvent) {
        self.reports.on_event(event);
        if let TaskStateEvent::TaskChanged {
            previous, current, ..
        } = event
        {
            if let Some(task) = current {
                self.logs
                    .track(task.name(), task.uid(), store_of(task.labels()).is_some());
            } else if let Some(task) = previous {
                self.logs.track(task.name(), task.uid(), false);
            }
        }
    }
}

/// The last applied desired state and the reconciler that applied it.
struct Reconcile {
    reconciler: Reconciler,
    applied: Option<Applied>,
}

/// State shared by the attempts of the three tasks.
struct Shared {
    api: Weak<SupervisorApi>,
    client: Client,
    agent_id: String,
    uptime: Arc<dyn UptimeSource>,
    base: PollRequest,
    schemas: Mutex<SchemaExchange>,
    reconcile: tokio::sync::Mutex<Reconcile>,
    reports: Arc<ReportBuffer>,
    logs: Arc<LogBuffer>,
    report_interval: Duration,
    full_report_interval: Duration,
    log_flush_interval: Duration,
    log_flush_bytes: usize,
    /// Whether the last Poll was answered; a failed Poll clears it.
    registered: AtomicBool,
    poll_hold: Hold,
    report_hold: Hold,
    logs_hold: Hold,
}

impl Shared {
    /// One Poll; applies the desired state it returns.
    async fn poll(self: Arc<Self>, ctx: TaskContext) -> Result<(), TaskError> {
        if self.api.strong_count() == 0 {
            return Err(TaskError::Canceled);
        }
        if wait_hold(&ctx, &self.poll_hold).await? {
            return Ok(());
        }
        let mut request = self.base.clone();
        request.uptime_seconds = i64::try_from(self.uptime.uptime_seconds()).unwrap_or(i64::MAX);
        if let Some(applied) = &self.reconcile.lock().await.applied {
            request.store_id = applied.store_id.clone();
            request.applied_revision = applied.revision;
        }
        let now = Instant::now();
        let attached = self.schemas().attach(&mut request, now);
        let response = match ctx.run_until_cancelled(self.client.poll(request)).await? {
            Ok(response) => {
                self.poll_hold.clear();
                if !self.registered.swap(true, Ordering::Relaxed) {
                    info!(
                        event = "control.registered",
                        store_id = %response.store_id,
                        revision = response.revision,
                        "registered with the control plane"
                    );
                }
                response
            }
            Err(status) => {
                self.registered.store(false, Ordering::Relaxed);
                return Err(failed("poll", &self.poll_hold, status));
            }
        };
        self.take_in(&attached, &response.want_schemas, now);

        let Some(desired) = response.desired else {
            return Ok(());
        };
        if response.store_id.is_empty() {
            return Err(TaskError::fail(
                "control plane sent a desired state without a store_id",
            ));
        }
        let Some(api) = self.api.upgrade() else {
            return Err(TaskError::Canceled);
        };
        let tasks = desired.tasks.len();
        let mut state = self.reconcile.lock().await;
        let applied = state
            .reconciler
            .apply(&api, &response.store_id, response.revision, desired)
            .await;
        let new_store = state
            .applied
            .as_ref()
            .is_none_or(|previous| previous.store_id != applied.store_id);
        if new_store || applied.purged_orphans {
            self.reports.mark_full();
        }
        self.reports.mark_changed();
        debug!(
            event = "control.applied",
            store_id = %applied.store_id,
            revision = applied.revision,
            tasks,
            failures = state.reconciler.failures().len(),
            purged_orphans = applied.purged_orphans,
            "desired state applied"
        );
        state.applied = Some(applied);
        Ok(())
    }

    /// One Report after the report interval, once a desired state is applied.
    async fn report(self: Arc<Self>, ctx: TaskContext) -> Result<(), TaskError> {
        if wait_hold(&ctx, &self.report_hold).await? {
            return Ok(());
        }
        ctx.run_until_cancelled(tokio::time::sleep(self.report_interval))
            .await?;
        let built = {
            let state = self.reconcile.lock().await;
            let Some(applied) = &state.applied else {
                return Ok(());
            };
            let Some(api) = self.api.upgrade() else {
                return Err(TaskError::Canceled);
            };
            self.reports.build(
                &api,
                applied,
                state.reconciler.failures(),
                Instant::now(),
                self.full_report_interval,
            )
        };
        let Some((mut request, pending)) = built else {
            return Ok(());
        };
        request.agent_id = self.agent_id.clone();
        match ctx.run_until_cancelled(self.client.report(request)).await {
            Ok(Ok(())) => {
                self.report_hold.clear();
                self.reports.sent(pending);
                Ok(())
            }
            Ok(Err(status)) => {
                self.reports.failed(pending);
                Err(failed("report", &self.report_hold, status))
            }
            Err(canceled) => {
                self.reports.failed(pending);
                Err(canceled)
            }
        }
    }

    /// One UploadLogs after the flush interval or once the flush size is buffered.
    async fn logs(self: Arc<Self>, ctx: TaskContext) -> Result<(), TaskError> {
        if self.api.strong_count() == 0 {
            return Err(TaskError::Canceled);
        }
        if wait_hold(&ctx, &self.logs_hold).await? {
            return Ok(());
        }
        ctx.run_until_cancelled(async {
            tokio::select! {
                () = tokio::time::sleep(self.log_flush_interval) => {}
                () = self.logs.wait_for(self.log_flush_bytes) => {}
            }
        })
        .await?;
        let records = self.logs.take(self.log_flush_bytes);
        if records.is_empty() {
            return Ok(());
        }
        let mut request = UploadLogsRequest {
            agent_id: self.agent_id.clone(),
            records,
        };
        self.logs.put_back(split_upload(&mut request));
        let records = request.records.clone();
        match ctx
            .run_until_cancelled(self.client.upload_logs(request))
            .await
        {
            Ok(Ok(())) => {
                self.logs_hold.clear();
                Ok(())
            }
            Ok(Err(status)) => {
                self.logs.put_back(records);
                Err(failed("upload_logs", &self.logs_hold, status))
            }
            Err(canceled) => {
                self.logs.put_back(records);
                Err(canceled)
            }
        }
    }

    /// Takes in what an answered Poll asks for and logs what it reports.
    fn take_in(&self, sent: &[SchemaFingerprint], want: &[String], now: Instant) {
        let mut exchange = self.schemas();
        let observation = exchange.observe(sent, want, now);
        if !sent.is_empty() {
            info!(
                event = "control.schemas_sent",
                count = sent.len(),
                "workload schemas sent"
            );
        }
        for fingerprint in &observation.still_requested {
            warn!(
                event = "control.schema_still_requested",
                fingerprint = %fingerprint,
                workload_types = %exchange.gvks(fingerprint),
                schema_bytes = exchange.schema_bytes(fingerprint),
                "control plane still requests a workload schema it was sent; resending at most every 5 minutes"
            );
        }
        if !observation.unknown.is_empty() {
            debug!(
                event = "control.schema_unknown_request",
                count = observation.unknown.len(),
                "control plane requested workload schemas this agent does not declare; ignored"
            );
        }
    }

    fn schemas(&self) -> MutexGuard<'_, SchemaExchange> {
        self.schemas.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Builds the task of one attempt kind.
fn attempts<F, Fut>(shared: &Arc<Shared>, attempt: F) -> TaskRef
where
    F: Fn(Arc<Shared>, TaskContext) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<(), TaskError>> + Send + 'static,
{
    let shared = Arc::clone(shared);
    TaskFn::arc(move |ctx: TaskContext| attempt(Arc::clone(&shared), ctx))
}

/// Waits at most [`HOLD_STEP`] of an active hold; returns whether one was active.
async fn wait_hold(ctx: &TaskContext, hold: &Hold) -> Result<bool, TaskError> {
    let Some(remaining) = hold.remaining() else {
        return Ok(false);
    };
    debug!(
        event = "control.retry_hold",
        wait_ms = remaining.as_millis() as u64,
        "control-plane call held"
    );
    ctx.run_until_cancelled(tokio::time::sleep(remaining.min(HOLD_STEP)))
        .await?;
    Ok(true)
}

/// Applies the hold a refused call advises and converts it into a retryable error.
///
/// A transient refusal, `Unavailable` or `ResourceExhausted` that holds the
/// next call, logs at debug; any other failure, such as a refused token or a
/// failed connection, logs a warning.
fn failed(call: &'static str, hold: &Hold, status: tonic::Status) -> TaskError {
    let held = hold.advise(&status);
    if held && matches!(status.code(), Code::Unavailable | Code::ResourceExhausted) {
        debug!(
            event = "control.call_failed",
            call,
            code = ?status.code(),
            message = status.message(),
            "control-plane call failed; retrying"
        );
    } else {
        warn!(
            event = "control.call_failed",
            call,
            code = ?status.code(),
            error = %describe(&status),
            "control-plane call failed; retrying"
        );
    }
    TaskError::fail_from(ControlError::Status(Box::new(status)))
}

/// The message of `status` and the sources behind it, such as a TLS or connect error.
fn describe(status: &tonic::Status) -> String {
    let mut text = status.message().to_owned();
    let mut source = status.source();
    while let Some(error) = source {
        let cause = error.to_string();
        if !text.contains(&cause) {
            text.push_str(": ");
            text.push_str(&cause);
        }
        source = error.source();
    }
    text
}

fn manifest(name: &str) -> Result<TaskManifest, ControlError> {
    let invalid =
        |error: &dyn Display| ControlError::InvalidConfig(format!("task {name}: {error}"));
    let embedded = EmbeddedSpec::new(TASK_REVISION).map_err(|error| invalid(&error))?;
    let spec = TaskSpec::builder(name, TaskWorkload::Embedded(embedded), ATTEMPT_TIMEOUT_MS)
        .restart(RestartPolicy::always())
        .backoff(BackoffPolicy {
            jitter: JitterPolicy::Full,
            first_ms: 1_000,
            max_ms: 60_000,
            factor: 2.0,
        })
        .build()
        .map_err(|error| invalid(&error))?;
    TaskManifest::new(name, spec).map_err(|error| invalid(&error))
}

/// Refuses a Poll that is over the request budget before any schema, and warns
/// about each declared schema that a Poll cannot carry even alone.
///
/// The request is measured with the largest uptime and revision the wire
/// carries; the headroom covers the store id.
fn check_request_budget(base: &PollRequest, schemas: &SchemaExchange) -> Result<(), ControlError> {
    let widest = PollRequest {
        uptime_seconds: i64::MAX,
        applied_revision: u64::MAX,
        ..base.clone()
    };
    let bytes = widest.encoded_len();
    if bytes > POLL_REQUEST_BUDGET {
        return Err(ControlError::InvalidConfig(format!(
            "the Poll request without schemas encodes to {bytes} bytes, over the request budget \
             of {POLL_REQUEST_BUDGET} bytes ({MAX_POLL_REQUEST_BYTES} minus \
             {POLL_REQUEST_HEADROOM_BYTES} of headroom); declare fewer runners or workload types, \
             or send less metadata"
        )));
    }
    for fingerprint in schemas.unsendable(&widest) {
        warn!(
            event = "control.schema_over_request_budget",
            fingerprint = %fingerprint,
            workload_types = %schemas.gvks(&fingerprint),
            schema_bytes = schemas.schema_bytes(&fingerprint),
            budget_bytes = POLL_REQUEST_BUDGET,
            "workload schema cannot fit in a Poll even alone; the control plane never receives it"
        );
    }
    Ok(())
}

fn base_request(config: &ControlConfig) -> PollRequest {
    PollRequest {
        id: config.agent_id.to_string(),
        name: config.name.clone(),
        os: os_info(),
        arch: std::env::consts::ARCH.to_owned(),
        platform: std::env::consts::OS.to_owned(),
        metadata: config.metadata.clone(),
        capabilities: Some(capabilities_to_proto(&config.capabilities)),
        ..PollRequest::default()
    }
}

/// Returns the OS name sent in each Poll.
///
/// Linux uses `PRETTY_NAME` from `/etc/os-release` when available.
/// It falls back to `/usr/lib/os-release`, then the Rust platform name.
fn os_info() -> String {
    #[cfg(target_os = "linux")]
    {
        for path in ["/etc/os-release", "/usr/lib/os-release"] {
            if let Ok(content) = std::fs::read_to_string(path) {
                for line in content.lines() {
                    if let Some(name) = line.strip_prefix("PRETTY_NAME=") {
                        return name.trim_matches('"').to_string();
                    }
                }
            }
        }
    }

    std::env::consts::OS.to_string()
}

/// Encodes the capability snapshot.
///
/// Runners keep their registration order and each runner its own canonically
/// ordered types. Each type carries the fingerprint of its schema; the schema
/// itself travels only when requested.
fn capabilities_to_proto(capabilities: &AgentCapabilities) -> ProtoAgentCapabilities {
    ProtoAgentCapabilities {
        runners: capabilities
            .runners()
            .iter()
            .map(|runner| ProtoRunner {
                name: runner.name().to_owned(),
                labels: runner
                    .labels()
                    .iter()
                    .map(|(key, value)| (key.to_owned(), value.to_owned()))
                    .collect(),
                workloads: runner
                    .workload_types()
                    .iter()
                    .map(|workload| ProtoWorkloadType {
                        api_version: workload.api_version().to_owned(),
                        kind: workload.kind().to_owned(),
                        schema_fingerprint: workload.fingerprint().as_str().to_owned(),
                    })
                    .collect(),
            })
            .collect(),
    }
}
