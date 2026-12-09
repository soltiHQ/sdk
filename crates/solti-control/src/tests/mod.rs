//! In-process Podium for the integration tests.
//!
//! [`FakePodium`] serves the generated `AgentService` on `127.0.0.1:0`.
//! It keeps one desired state, holds a Poll until the store or revision moves
//! past what the agent applied or its hold ends, and records every call.
//! [`Capture`] records the client's `tracing` events.

mod podium;

use std::collections::VecDeque;
use std::fmt::{self, Write as _};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use solti_core::SupervisorApi;
use solti_model::AgentId;
use tokio::net::TcpListener;
use tokio::sync::watch;
use tonic::transport::server::TcpIncoming;
use tonic::{Code, Request, Response, Status};
use tonic_types::{ErrorDetails, StatusExt};
use tracing::dispatcher::DefaultGuard;
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Level, Metadata, Subscriber};

use crate::proto::agent::agent_service_server::{AgentService, AgentServiceServer};
use crate::proto::agent::{
    DesiredState, DesiredTask, PollRequest, PollResponse, ReportRequest, ReportResponse,
    UploadLogsRequest, UploadLogsResponse,
};
use crate::test_support::{EXAMPLE_KIND, capabilities, manifest_with_body, supervisor_with_sinks};
use crate::{Control, ControlConfig, ControlConfigBuilder};

/// Hold of a Poll that has nothing new for the agent.
pub(super) const HOLD: Duration = Duration::from_secs(2);

/// Bearer token the authenticating server expects.
pub(super) const TOKEN: &str = "podium-test-token";

/// Bound of every wait on recorded state.
const WAIT: Duration = Duration::from_secs(20);

/// One recorded call.
#[derive(Clone, Debug)]
pub(super) struct Call<T> {
    pub(super) at: Instant,
    pub(super) authorized: bool,
    pub(super) accepted: bool,
    pub(super) message: T,
}

/// Desired state served to the agent and the calls it made.
#[derive(Default)]
pub(super) struct State {
    pub(super) store_id: String,
    pub(super) revision: u64,
    pub(super) desired: DesiredState,
    pub(super) want_schemas: Vec<String>,
    pub(super) polls: Vec<Call<PollRequest>>,
    pub(super) reports: Vec<Call<ReportRequest>>,
    pub(super) uploads: Vec<Call<UploadLogsRequest>>,
    poll_failures: VecDeque<Duration>,
    report_failures: usize,
}

pub(super) struct FakePodium {
    state: Mutex<State>,
    changed: watch::Sender<u64>,
    hold: Duration,
    authorization: Option<String>,
}

impl FakePodium {
    /// Replaces the desired state and wakes held Polls.
    pub(super) fn set_desired(
        &self,
        store_id: &str,
        revision: u64,
        tasks: Vec<DesiredTask>,
        purge_orphans: bool,
    ) {
        {
            let mut state = self.lock();
            state.store_id = store_id.to_owned();
            state.revision = revision;
            state.desired = DesiredState {
                tasks,
                purge_orphans,
            };
        }
        self.changed.send_modify(|version| *version += 1);
    }

    /// Asks for these schema fingerprints until a Poll carries them.
    pub(super) fn want_schemas(&self, fingerprints: Vec<String>) {
        self.lock().want_schemas = fingerprints;
    }

    /// Refuses the next Poll with `Unavailable` and a `RetryInfo` delay.
    pub(super) fn fail_next_poll(&self, retry_after: Duration) {
        self.lock().poll_failures.push_back(retry_after);
    }

    /// Refuses the next `count` Reports with `Unavailable` and returns the
    /// index the first of them will take in [`State::reports`].
    pub(super) fn fail_next_reports(&self, count: usize) -> usize {
        let mut state = self.lock();
        state.report_failures = count;
        state.reports.len()
    }

    pub(super) fn inspect<T>(&self, read: impl FnOnce(&State) -> T) -> T {
        read(&self.lock())
    }

    fn authorized<T>(&self, request: &Request<T>) -> bool {
        self.authorization.as_deref().is_none_or(|expected| {
            request
                .metadata()
                .get("authorization")
                .and_then(|value| value.to_str().ok())
                == Some(expected)
        })
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn answer(&self, request: &PollRequest, wait: bool) -> Option<PollResponse> {
        let state = self.lock();
        let moved = request.store_id != state.store_id || state.revision > request.applied_revision;
        (moved || !wait).then(|| PollResponse {
            store_id: state.store_id.clone(),
            revision: state.revision,
            desired: moved.then(|| state.desired.clone()),
            want_schemas: state.want_schemas.clone(),
        })
    }
}

#[tonic::async_trait]
impl AgentService for FakePodium {
    async fn poll(&self, request: Request<PollRequest>) -> Result<Response<PollResponse>, Status> {
        let authorized = self.authorized(&request);
        let request = request.into_inner();
        let mut changed = self.changed.subscribe();
        {
            let mut state = self.lock();
            let failure = if authorized {
                state.poll_failures.pop_front()
            } else {
                None
            };
            state.polls.push(Call {
                at: Instant::now(),
                authorized,
                accepted: authorized && failure.is_none(),
                message: request.clone(),
            });
            if !authorized {
                return Err(Status::unauthenticated("invalid bearer token"));
            }
            if let Some(retry_after) = failure {
                return Err(Status::with_error_details(
                    Code::Unavailable,
                    "control plane unavailable",
                    ErrorDetails::with_retry_info(Some(retry_after)),
                ));
            }
            for schema in &request.schemas {
                state
                    .want_schemas
                    .retain(|fingerprint| *fingerprint != schema.fingerprint);
            }
        }
        let deadline = tokio::time::Instant::now() + self.hold;
        loop {
            if let Some(response) = self.answer(&request, true) {
                return Ok(Response::new(response));
            }
            tokio::select! {
                _ = changed.changed() => {}
                () = tokio::time::sleep_until(deadline) => break,
            }
        }
        let response = self.answer(&request, false).expect("answer without wait");
        Ok(Response::new(response))
    }

    async fn report(
        &self,
        request: Request<ReportRequest>,
    ) -> Result<Response<ReportResponse>, Status> {
        let authorized = self.authorized(&request);
        let mut state = self.lock();
        let failing = authorized && state.report_failures > 0;
        if failing {
            state.report_failures -= 1;
        }
        state.reports.push(Call {
            at: Instant::now(),
            authorized,
            accepted: authorized && !failing,
            message: request.into_inner(),
        });
        if !authorized {
            return Err(Status::unauthenticated("invalid bearer token"));
        }
        if failing {
            return Err(Status::unavailable("control plane unavailable"));
        }
        Ok(Response::new(ReportResponse {}))
    }

    async fn upload_logs(
        &self,
        request: Request<UploadLogsRequest>,
    ) -> Result<Response<UploadLogsResponse>, Status> {
        let authorized = self.authorized(&request);
        self.lock().uploads.push(Call {
            at: Instant::now(),
            authorized,
            accepted: authorized,
            message: request.into_inner(),
        });
        if !authorized {
            return Err(Status::unauthenticated("invalid bearer token"));
        }
        Ok(Response::new(UploadLogsResponse {}))
    }
}

/// A running [`FakePodium`]; dropping it stops the server.
pub(super) struct Server {
    pub(super) podium: Arc<FakePodium>,
    endpoint: String,
    task: tokio::task::JoinHandle<()>,
}

impl Server {
    /// Serves a Podium that holds idle Polls for `hold` and, with `token`,
    /// refuses calls without that bearer token.
    pub(super) async fn start(hold: Duration, token: Option<&str>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind test Podium");
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let podium = Arc::new(FakePodium {
            state: Mutex::new(State::default()),
            changed: watch::channel(0).0,
            hold,
            authorization: token.map(|token| format!("Bearer {token}")),
        });
        let service = AgentServiceServer::from_arc(Arc::clone(&podium));
        let task = tokio::spawn(async move {
            tonic::transport::Server::builder()
                .add_service(service)
                .serve_with_incoming(TcpIncoming::from(listener))
                .await
                .expect("test Podium serves");
        });
        Self {
            podium,
            endpoint,
            task,
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Starts a supervisor wired to a [`Control`] that talks to `server`.
///
/// Reports and log uploads run every 100 ms; `tune` adjusts the rest.
pub(super) async fn agent(
    server: &Server,
    tune: impl FnOnce(ControlConfigBuilder) -> ControlConfigBuilder,
) -> Arc<SupervisorApi> {
    agent_at(server.endpoint.clone(), tune).await
}

/// [`agent`] for any endpoint, such as one that refuses connections.
pub(super) async fn agent_at(
    endpoint: String,
    tune: impl FnOnce(ControlConfigBuilder) -> ControlConfigBuilder,
) -> Arc<SupervisorApi> {
    let builder = ControlConfig::builder(
        AgentId::new("agent-1").unwrap(),
        "Agent 1",
        endpoint,
        capabilities(),
    )
    .report_interval_ms(100)
    .log_flush_interval_ms(100);
    let config = tune(builder).build().expect("control config");
    let control = Control::new(config, Arc::new(|| 42)).expect("Control::new");
    let api = Arc::new(supervisor_with_sinks(control.state_sink(), control.output_sink()).await);
    control.start(&api).await.expect("Control::start");
    api
}

/// Polls `check` until it returns a value, for at most [`WAIT`].
pub(super) async fn eventually<T>(what: &str, mut check: impl FnMut() -> Option<T>) -> T {
    let wait = async {
        loop {
            if let Some(value) = check() {
                return value;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    tokio::time::timeout(WAIT, wait)
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {what}"))
}

/// A desired task that prints `line` once and succeeds.
pub(super) fn echo(store: &str, name: &str, line: &str) -> DesiredTask {
    chatty(store, name, line, 1)
}

/// A desired task that prints `line` `repeat` times and succeeds.
pub(super) fn chatty(store: &str, name: &str, line: &str, repeat: u64) -> DesiredTask {
    DesiredTask {
        manifest: Some(manifest_with_body(
            Some(store),
            name,
            60_000,
            EXAMPLE_KIND,
            serde_json::json!({ "wait": false, "echo": line, "repeat": repeat }),
        )),
        cancel_epoch: 0,
    }
}

/// One captured `tracing` event: when, at which level, and its fields as `name=value`.
#[derive(Clone, Debug)]
pub(super) struct Captured {
    pub(super) at: Instant,
    pub(super) level: Level,
    pub(super) fields: String,
}

/// Records the `solti_control` events of the thread it is installed on.
///
/// The tests run on the current-thread runtime, so the embedded tasks log on
/// the test's thread.
#[derive(Default)]
pub(super) struct Capture(Mutex<Vec<Captured>>);

impl Capture {
    /// Installs a capture as the thread's default subscriber until the guard drops.
    pub(super) fn install() -> (Arc<Self>, DefaultGuard) {
        let capture = Arc::new(Self::default());
        let dispatch = tracing::Dispatch::new(CaptureSubscriber(Arc::clone(&capture)));
        let guard = tracing::dispatcher::set_default(&dispatch);
        tracing::callsite::rebuild_interest_cache();
        (capture, guard)
    }

    /// The captured events whose fields contain `text`, oldest first.
    pub(super) fn events(&self, text: &str) -> Vec<Captured> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .filter(|event| event.fields.contains(text))
            .cloned()
            .collect()
    }
}

struct CaptureSubscriber(Arc<Capture>);

impl Subscriber for CaptureSubscriber {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        metadata.target().starts_with("solti_control")
    }

    fn new_span(&self, _span: &Attributes<'_>) -> Id {
        Id::from_u64(1)
    }

    fn record(&self, _span: &Id, _values: &Record<'_>) {}

    fn record_follows_from(&self, _span: &Id, _follows: &Id) {}

    fn event(&self, event: &Event<'_>) {
        let mut fields = Fields(String::new());
        event.record(&mut fields);
        self.0
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(Captured {
                at: Instant::now(),
                level: *event.metadata().level(),
                fields: fields.0,
            });
    }

    fn enter(&self, _span: &Id) {}

    fn exit(&self, _span: &Id) {}
}

struct Fields(String);

impl Visit for Fields {
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        let _ = write!(self.0, "{}={value:?} ", field.name());
    }
}
