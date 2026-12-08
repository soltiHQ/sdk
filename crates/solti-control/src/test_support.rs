use std::sync::Arc;
use std::time::Duration;

use solti_core::SupervisorApi;
use solti_model::{Task, TaskId, TaskPhase, TaskQuery, WorkloadDecl};
use solti_runner::{BuildContext, RunId, Runner, RunnerError, RunnerRouter};
use taskvisor::{TaskContext, TaskError, TaskFn, TaskRef};

use crate::managed_by_value;
use crate::proto::agent::DesiredTask;
use crate::proto::task as proto_task;

pub(crate) const EXAMPLE_API_VERSION: &str = "workloads.example.io/v1";
pub(crate) const EXAMPLE_KIND: &str = "ExampleJob";

struct ExampleRunner;

#[solti_runner::async_trait]
impl Runner for ExampleRunner {
    fn name(&self) -> &str {
        "control-test"
    }

    fn workload_types(&self) -> Vec<WorkloadDecl> {
        vec![WorkloadDecl::object(EXAMPLE_API_VERSION, EXAMPLE_KIND)]
    }

    async fn build_task(
        &self,
        task: &Task,
        _run_id: &RunId,
        _context: &BuildContext,
        _cancellation: &solti_runner::BuildCancellation,
        _scope: &mut solti_runner::BuildScope,
    ) -> Result<TaskRef, RunnerError> {
        let wait = match task.spec().workload() {
            solti_model::TaskWorkload::Routed(workload) => workload
                .body()
                .get("wait")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false),
            _ => false,
        };
        Ok(TaskFn::arc(move |ctx: TaskContext| async move {
            if wait {
                ctx.cancelled().await;
            }
            Ok::<(), TaskError>(())
        }))
    }
}

pub(crate) async fn supervisor() -> SupervisorApi {
    start(None).await
}

pub(crate) async fn supervisor_with_sink(sink: solti_core::TaskStateSinkHandle) -> SupervisorApi {
    start(Some(sink)).await
}

async fn start(sink: Option<solti_core::TaskStateSinkHandle>) -> SupervisorApi {
    let mut router = RunnerRouter::new();
    router.register(Arc::new(ExampleRunner)).unwrap();
    let mut builder = SupervisorApi::builder(router);
    if let Some(sink) = sink {
        builder = builder.with_state_sink(sink);
    }
    builder.start().await.expect("SupervisorApiBuilder::start")
}

pub(crate) fn manifest(
    store_label: Option<&str>,
    name: &str,
    timeout_ms: u64,
    wait: bool,
) -> proto_task::TaskManifest {
    manifest_of_kind(store_label, name, timeout_ms, wait, EXAMPLE_KIND)
}

pub(crate) fn manifest_of_kind(
    store_label: Option<&str>,
    name: &str,
    timeout_ms: u64,
    wait: bool,
    kind: &str,
) -> proto_task::TaskManifest {
    let labels = store_label
        .map(|store| [(crate::MANAGED_BY_LABEL.to_owned(), managed_by_value(store))].into())
        .unwrap_or_default();
    proto_task::TaskManifest {
        api_version: "solti.io/v1".into(),
        kind: "Task".into(),
        metadata: Some(proto_task::TaskManifestMeta {
            name: name.into(),
            labels,
            annotations: Default::default(),
        }),
        spec: Some(proto_task::TaskSpec {
            slot: name.into(),
            workload: Some(proto_task::TaskWorkload {
                api_version: EXAMPLE_API_VERSION.into(),
                kind: kind.into(),
                spec: Some(proto_task::task_workload::Spec::Extension(
                    proto_task::ExtensionTask {
                        spec: Some(proto_task::RawExtension {
                            raw: serde_json::to_vec(&serde_json::json!({ "wait": wait })).unwrap(),
                        }),
                    },
                )),
            }),
            timeout_ms,
            restart: proto_task::RestartPolicy::Never as i32,
            restart_interval_ms: None,
            backoff: Some(proto_task::BackoffPolicy {
                jitter: proto_task::JitterPolicy::None as i32,
                first_ms: 100,
                max_ms: 1_000,
                factor: 2.0,
            }),
            admission: proto_task::AdmissionPolicy::DropIfRunning as i32,
            max_retries: None,
            runner_selector: None,
        }),
    }
}

pub(crate) fn desired(
    store: &str,
    name: &str,
    timeout_ms: u64,
    wait: bool,
    cancel_epoch: u64,
) -> DesiredTask {
    DesiredTask {
        manifest: Some(manifest(Some(store), name, timeout_ms, wait)),
        cancel_epoch,
    }
}

pub(crate) fn id(name: &str) -> TaskId {
    TaskId::new(name).unwrap()
}

pub(crate) async fn wait_for_phase(api: &SupervisorApi, name: &str, phase: TaskPhase) -> Task {
    let name = id(name);
    let wait = async {
        loop {
            if let Some(task) = api.get_task(&name)
                && *task.phase() == phase
            {
                return task;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(10), wait)
        .await
        .unwrap_or_else(|_| panic!("task {name} did not reach {phase:?}"))
}

pub(crate) fn names(api: &SupervisorApi) -> Vec<String> {
    let mut names: Vec<String> = api
        .query_tasks(&TaskQuery::new().with_limit(1000))
        .unwrap()
        .items
        .iter()
        .map(|task| task.name().to_string())
        .collect();
    names.sort();
    names
}
