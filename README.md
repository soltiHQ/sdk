# Solti SDK

[![Crates.io](https://img.shields.io/crates/v/solti.svg)](https://crates.io/crates/solti)
[![docs.rs](https://docs.rs/solti/badge.svg)](https://docs.rs/solti)
[![Minimum Rust 1.90](https://img.shields.io/badge/rust-1.90%2B-orange.svg)](https://rust-lang.org)
[![Apache 2.0](https://img.shields.io/badge/license-Apache2.0-blue.svg)](./LICENSE)

> Build task-execution agents from Kubernetes-shaped resources, pluggable runners, and a pull-model Podium client.

Solti is a modular Rust SDK.
It provides the resource model, routing, reconciliation, execution backends, calendar scheduling, the Podium control-plane client, TLS, logging, and metrics used by an agent binary.

Your binary selects the required crates or enables them through the `solti` umbrella crate.
Your binary still owns configuration, deployment, and the final security boundary.

Solti uses [Taskvisor](https://github.com/soltiHQ/taskvisor) for supervised attempt lifecycles.

| [Documentation](docs/index.md) | [Quick start](#quick-start) | [Architecture](#architecture) | [Platform limits](#execution-backends-and-platform-limits) | [Examples](#examples) |

## Documentation

The [SDK guides](docs/index.md) follow processes across crates: building an
agent, managing desired work, executing workloads, connecting to Podium, and operating
the runtime. Each guide identifies the participants, ownership, and guarantees.

Start with the [mental model](docs/mental-model.md), use the
[architecture map](docs/architecture.md) to locate a responsibility, or choose
a runnable program from the [complete example catalog](docs/example-catalog.md).
The [API reference map](docs/api-reference.md) links all product crates.

## The stack you stop wiring

A task agent needs more than process spawning.
It must validate desired state, select a runtime, reconcile changes, supervise attempts, expose status, and shut down cleanly.

Solti separates those responsibilities:

| Concern            | SDK boundary                                                   |
|--------------------|----------------------------------------------------------------|
| Resource contract  | Kubernetes-shaped `Task`, metadata, spec, status, and watches  |
| Workload selection | GVK routing plus optional runner label selectors               |
| Desired state      | Asynchronous latest-wins reconciliation                        |
| Attempt lifecycle  | Taskvisor restart, timeout, cancellation, and admission        |
| Execution          | Subprocess, native containerd 2.x, or application-owned runner |
| Control plane      | Outbound gRPC pull client of Podium: desired state, reports, logs |
| Operations         | TLS, logging, Prometheus, and live output                      |

Each layer has a direct crate.
The umbrella crate only forwards features and namespaces.

## Check the fit first

Use Solti when a binary needs versioned Task resources, declared workload types, desired-state reconciliation, or a pull-model control-plane client.

If the process only needs to supervise ordinary async functions, use [Taskvisor](https://github.com/soltiHQ/taskvisor) directly.
It has a smaller API and no resource or control-plane layer.

Solti is not a durable job system or a control plane.
Core state and live output are process-local.
A compatible control plane, persistent storage, authorization policy, and deployment topology remain separate concerns.

## Quick start

Add the umbrella crate with only the required capabilities:

```toml
[dependencies]
solti = { version = "0.0", features = ["core", "exec-subprocess"] }
tokio = { version = "1", features = ["macros", "rt", "time"] }
```

Put this in `src/main.rs`, then run `cargo run`.
The parent registers a subprocess runner and supervises one execution of the same binary.

```rust,no_run
use std::{env, io, time::Duration};

use solti::{
    core::SupervisorApi,
    exec::subprocess::{SubprocessMode, SubprocessSpec, register_subprocess_runner},
    model::{Flag, RestartPolicy, TaskEnv, TaskManifest, TaskSpec, TaskWorkload},
    runner::RunnerRouter,
};

const CHILD_MODE: &str = "--solti-quick-start-child";

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    if env::args().nth(1).as_deref() == Some(CHILD_MODE) {
        println!("hello from the supervised subprocess");
        return Ok(());
    }

    let mut router = RunnerRouter::new();
    let subprocess_runner = register_subprocess_runner(&mut router, "default")?;
    let supervisor = SupervisorApi::builder(router).start().await?;

    let command = env::current_exe()?.to_string_lossy().into_owned();
    let workload = TaskWorkload::from_body(&SubprocessSpec::new(
        SubprocessMode::Command {
            command,
            args: vec![CHILD_MODE.into()],
        },
        TaskEnv::new(),
        None,
        Flag::enabled(),
    ))?;
    let spec = TaskSpec::builder("quick-start", workload, 30_000_u64)
        .restart(RestartPolicy::Never)
        .build()?;
    let committed = supervisor
        .create_task(TaskManifest::new("quick-start", spec)?)
        .await?;
    let name = committed.name().clone();
    println!("committed {name}");

    let phase = tokio::time::timeout(Duration::from_secs(35), async {
        loop {
            let task = supervisor
                .get_task(&name)
                .ok_or_else(|| io::Error::other("task disappeared"))?;
            let phase = task.status().phase();
            if phase.is_terminal() {
                break Ok::<_, io::Error>(phase);
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await??;

    println!("finished {name}: {phase}");
    supervisor.shutdown().await?;
    subprocess_runner.shutdown(Duration::from_secs(5)).await?;
    Ok(())
}
```

`create_task` returns after desired state is committed.
Reconciliation and execution continue asynchronously.

The complete lifecycle with live output and history is in [task_subprocess.rs](crates/solti/examples/task_subprocess.rs).

## Build only what you need

All `solti` features are disabled by default.
Higher-level features enable their required lower layers.

| Binary requirement                 | Start with                                                              |
|------------------------------------|-------------------------------------------------------------------------|
| Resource types                     | `model`                                                                 |
| Resource types and JSON Schema     | `model-schema`                                                          |
| Custom runner registration         | `runner`                                                                |
| Conditional sequential workloads   | `chain`                                                                 |
| Calendar-based async work          | `cron`                                                                  |
| In-process desired-state runtime   | `core`                                                                  |
| Subprocess task runtime            | `core`, `exec-subprocess`                                               |
| Native containerd task runtime     | `core`, `exec-containerd`                                               |
| Podium agent over plaintext gRPC   | `control`, `exec-subprocess`                                            |
| Podium agent over HTTPS            | `control-tls`, `exec-subprocess`                                        |
| Complete standard integration set  | `full`                                                                  |

`exec-containerd` is a native containerd 2.x adapter.
It is not a Docker, CRI, or Docker Compose integration.

## Architecture

The component graph is acyclic.
Arrows in the diagram point toward the dependency or runtime contract being consumed.

<p align="center">
  <img src="https://raw.githubusercontent.com/soltiHQ/.github/main/assets/schema/solti-sdk-components.png" alt="Solti SDK component boundaries: the solti umbrella crate selects optional control-plane, operations, execution, and runtime crates while core and execution meet through the runner contract above the shared model and Taskvisor" width="968">
</p>

`solti-core` never depends on `solti-exec`.
Execution backends implement the `solti-runner` contract and are registered by the binary.

`solti-control` is an outbound client of Podium.
It depends on core and model, and the agent that uses it listens on no port.

`solti-tls` has no SDK dependencies.
`solti-prometheus` connects to producers only through feature-selected adapters.

## Crates

| Crate                                         | Owns                                                                |
|-----------------------------------------------|---------------------------------------------------------------------|
| [`solti`](crates/solti)                       | Umbrella feature forwarding and canonical namespaces                |
| [`solti-model`](crates/solti-model)           | Resources, workloads, policies, selectors, capabilities, and tokens |
| [`solti-runner`](crates/solti-runner)         | Runner contract, GVK routing, selectors, and execution context      |
| [`solti-chain`](crates/solti-chain)           | Conditional sequential composition of nested workloads              |
| [`solti-core`](crates/solti-core)             | Desired state, reconciliation, watches, history, and live output    |
| [`solti-exec`](crates/solti-exec)             | Execution backends and host-process controls                        |
| [`solti-control`](crates/solti-control)       | Podium pull client: desired state, reports, and log upload          |
| [`solti-tls`](crates/solti-tls)               | TLS and mTLS identities, trust roots, and rustls configuration      |
| [`solti-observe`](crates/solti-observe)       | Structured logging and supervised timezone refresh                  |
| [`solti-prometheus`](crates/solti-prometheus) | Metrics adapters, collectors, and exporter endpoint                 |

Depend on one component crate when one boundary is enough.
Use `solti` when a binary composes several components.

## Task resources

Solti follows Kubernetes resource conventions.
A `Task` has `apiVersion`, `kind`, `metadata`, `spec`, and `status`.

The caller owns desired fields.
Core owns UID, resource version, generation, timestamps, status, and conditions.

A workload is a routed `{apiVersion, kind, spec}` envelope, or `Embedded`.
Each runner declares the workload types it runs: a GVK, the JSON Schema of the `spec`, and a check of the body.
The agent advertises the schemas' fingerprints to the control plane and sends the schemas on request, so Podium validates a spec before it deploys it.

| GVK | Provided by | Body |
|---|---|---|
| `exec.solti.io/v1` `Subprocess` | `solti-exec` | Command or script, environment, working directory |
| `exec.solti.io/v1` `Container` | `solti-exec` | Image, command, arguments, environment |
| `chain.solti.io/v1alpha1` `Chain` | `solti-chain` | Entry step and steps with their nested workloads |
| `solti.io/v1` `Embedded` | `solti-model` | In-process implementation revision; never routed |

Application-owned types use any other group; the `solti.io` group is reserved.
Routing is first-match: the first runner, in registration order, whose exact GVK and labels match.
Podium evaluates that runner, and there is no schema-aware routing.
Core runs that runner's check at admission, before a write commits.
There is no WASM type; an application that embeds an engine declares its own.
See [routing and custom runners](docs/routing-and-custom-runners.md) and, for an upgrade, [migrating from 0.0.9 to 0.0.10](docs/migrating-from-0-0.md).

`Embedded` carries an in-process `TaskRef` supplied by the binary.
It bypasses runner routing and is never declared as a workload type.

### Conditional chains

The optional `solti-chain` runner represents a Chain as one ordinary Task.
Its steps are nested workloads, and exactly one step is active at a time.
Each successful or failed step may select one next step.

Chain is a declared workload type under `Task.spec.workload`.
It needs no resource type beyond the declared workload.

The outer Task owns timeout, restart, backoff, admission, cancellation, status, history, and output.
Steps are not child Task resources and do not have independent lifecycle policies.
Restarting the outer Task starts the chain again from its entry step.

## Reconciliation and execution

Create and apply commit desired state before runtime work begins.
The resource status reports the observed result through phase, generation, attempt, and the `Reconciled` condition.

<p align="center">
  <img src="https://raw.githubusercontent.com/soltiHQ/.github/main/assets/schema/solti-sdk-reconciliation.png" alt="Solti reconciliation: a Task manifest is committed to in-memory state, the latest generation is routed by workload GVK or supplied as an embedded TaskRef, Taskvisor supervises attempts, and status, history, watches, and live output expose the observed result" width="760">
</p>

Reconciliation is latest-wins.
An older generation is discarded before expensive runner construction when a newer generation is already committed.

There is no staged rollout or availability guarantee.
In-flight side effects may finish before the next reconciliation compensates for them.

Core does not run an infinite reconciliation retry queue.
Applying an identical manifest schedules one manual retry only when `Reconciled=False`.

Taskvisor owns attempt restart, backoff, timeout, admission, and cancellation.
Core retains bounded `TaskRun` history separately from the current Task status.
Current retained run values have a separate 256 MiB compact JSON budget by
default. This logical payload bound does not measure allocator overhead or RSS.

## Control plane

`solti-control` connects one agent to the Podium control plane in the pull model.
The agent opens every connection and listens on no control port.

`Control` runs as three embedded tasks inside the agent's own supervisor:

| Task                   | Does                                                                      |
|------------------------|---------------------------------------------------------------------------|
| `solti-control-poll`   | Long-polls `solti.agent.v1.AgentService` (up to 25 s) for the desired set |
| `solti-control-report` | Reports changes about every second and a full report every 5 minutes     |
| `solti-control-logs`   | Uploads task output: flush about every second or at 256 KiB              |

Tasks labeled `solti.io/managed-by: podium.<store_id>` by the agent's Podium store are reconciled.
Tasks without the label are never touched.
Tasks of another store are orphans, kept until Podium sends `purge_orphans`.

The log buffer holds 8 MiB of encoded records.
The oldest records are dropped first and reported as `Lagged`.
One upload is at most 1 MiB.
Every failed call is retried with backoff and honors `RetryInfo`.

Create `Control` before the supervisor, pass its state and output sinks to the builder, then start it:

```rust,no_run
use std::sync::Arc;

use solti::{
    control::{Control, ControlConfig, MonotonicUptime},
    core::SupervisorApi,
    model::AgentId,
    runner::RunnerRouter,
};

# async fn run() -> Result<(), Box<dyn std::error::Error>> {
let router = RunnerRouter::new();
let config = ControlConfig::builder(
    AgentId::new("agent-1")?,
    "Agent 1",
    "http://127.0.0.1:50061",
    router.capabilities(),
)
.build()?;
let control = Control::new(config, Arc::new(MonotonicUptime::new()))?;
let api = Arc::new(
    SupervisorApi::builder(router)
        .with_state_sink(control.state_sink())
        .with_output_sink(control.output_sink())
        .start()
        .await?,
);
control.start(&api).await?;
# Ok(())
# }
```

Read [Connect an agent to Podium](docs/control-plane.md) for tokens, TLS, and limits.

## Authentication and TLS

`solti-model::Token` is a redacted bearer secret with constant-time comparison.
`solti-control` sends it with every request.
A token requires HTTPS by default.
An explicit `allow_insecure_token_transport()` escape hatch exists for controlled
development or loopback endpoints.

The token authenticates the agent to Podium.
The SDK does not provide users, tenants, RBAC rules, policy storage, secret rotation, or secret persistence.

`solti-tls` separates server identity, client identity, and trust roots.
`control-tls` lets the control client connect to `https://` endpoints, with platform roots or custom roots through `ClientTlsConfig`; any `https://` endpoint needs it.
The agent authenticates by token only, so a client identity is refused.

## Execution backends and platform limits

> Native containerd execution is Linux-only. macOS can build the adapter and inspect its configuration, but it cannot start a native container attempt.

| Runtime path             | Current platform contract                                 | Isolation boundary                            |
|--------------------------|-----------------------------------------------------------|-----------------------------------------------|
| `Embedded`               | Application's supported Tokio targets                     | Same process; no operating-system isolation   |
| `Subprocess`             | Linux and macOS                                           | Child process; Unix session and process group |
| Non-Unix subprocess path | Implementation exists; Windows is not currently supported | Child process only                            |
| Custom container engine  | Defined by the application adapter                        | Defined by that engine                        |
| Native containerd 2.x    | Linux host and Linux container images                     | OCI runtime plus containerd task lifecycle    |

### Host-process controls

The subprocess path always validates configuration before runner registration.
Configured controls fail closed when the current platform cannot enforce them.

| Control                                           | Platform |
|---------------------------------------------------|----------|
| Session, process group, signal reset, umask       | Unix     |
| `RLIMIT_NOFILE`, `RLIMIT_FSIZE`, core dumps       | Unix     |
| Pinned working directory                          | Unix     |
| Explicit descriptor passlist with `close_range`   | Linux    |
| Atomic `posix_spawn` descriptor passlist          | macOS    |
| Parent snapshot plus child descriptor-table sweep | macOS fallback; other Unix |
| cgroup v2 CPU, memory, and process limits         | Linux    |
| Mount, network, IPC, UTS, and cgroup namespaces   | Linux    |
| UID, GID, supplementary groups, capabilities      | Linux    |
| `no_new_privs` and seccomp denylist               | Linux    |

The default subprocess backend does not enable optional resource or security controls.
It clears the inherited environment, pins the working directory on Unix, restricts descriptor inheritance, and owns child cleanup.
On Linux, a configured subprocess user ID that differs from both the real and
effective agent user IDs requires the agent process to retain effective
`CAP_KILL` so process-group cleanup remains enforceable. A subprocess policy
that retains child `CAP_SETUID` requires the same parent authority.
All runtime threads that can poll those attempts must retain that authority.

These controls harden a host process.
They do not form a complete sandbox for untrusted code.

### Native containerd 2.x

The built-in adapter connects to one explicit Unix socket and namespace.
It does not start or discover containerd.

It requires:

- a Linux host;
- containerd major version 2;
- configured snapshotter and OCI runtime plugins;
- a cached or reachable Linux image;
- an I/O root visible at the same path to the SDK process and containerd;
- `protoc` during builds that compile `containerd-client` bindings.

Network mode is either `none` or `host`.
`none` creates an OCI network namespace without configuring interfaces.
`host` shares the host network namespace.

The adapter does not provide bridge networking, CNI, CRI, port publishing, volumes, or Docker Compose semantics.
The final binary must add those layers if its product requires them.

Run [task_containerd.rs](crates/solti/examples/task_containerd.rs) on a prepared Linux host.
On other platforms the example prints the prerequisite and exits without contacting a daemon.

## State, output, and production limits

Keep these boundaries explicit:

- Core stores Tasks, runs, watch history, and runtime bindings in memory.
- Core retains at most 1024 current Task resources by default.
- Core also retains at most 256 MiB of aggregate TaskManifest bytes by default.
- Current TaskRun values have a separate 256 MiB aggregate compact JSON budget.
- Every current Task counts, including embedded, pending, running, and terminal Tasks.
- Task count, TaskManifest bytes, and current TaskRun bytes are independent limits.
- The TaskManifest budget measures compact canonical TaskManifest JSON. The
  TaskRun budget counts each value currently present in query state once.
- At the count limit, Core rejects new names. At the byte limit, it also rejects
  existing applies that would increase retained bytes past the budget.
- Shrinking and no-op applies remain allowed. Admission never evicts a Task.
- Current-run overflow compacts the globally oldest completed runs. When active
  values alone exceed a smaller custom budget, lifecycle processing and state
  persistence continue while the new active value is omitted from query state.
- `StateConfig` can configure or disable each retained-state limit before startup.
- Serialized byte budgets are logical payload bounds, not allocator or RSS limits.
- Process restart loses all core state.
- Live output is bounded and lossy.
- Core does not persist or replay output by itself.
- Optional core hooks can forward task, run, and output events to an
  application-owned store.
- Lossless state-hook admission has independent event-count and payload-byte
  bounds. The payload bound defaults to 256 MiB and applies backpressure before
  the authoritative state or spawn critical section.
- A slow output subscriber receives `Lagged` after events are dropped.
- Watch history is bounded by change count and serialized Task bytes.
- A watch can resume only while its resource version remains retained.
- Snapshot pagination is consistent only while its continuation remains valid.
- Task and TaskRun list pages are bounded by count and a 4 MiB native response limit.
- Reconciliation is latest-wins and has no staged availability guarantee.
- Control-plane connection state is not persisted.
- A bearer token alone does not provide authorization or tenant isolation.
- Host-process controls are hardening, not a complete untrusted-code sandbox.
- The native container adapter provides no CRI or CNI implementation.
- The SDK contains no durable log sink.
- The SDK contains no control-plane server.

Use the persistence hooks with an external store when tasks or logs must
survive process termination. The application owns delivery retries and its
restart recovery flow. The SDK does not load persisted state at startup.
Install application authorization and sandbox policy at the binary or service boundary.

## Feature flags

All umbrella features are off by default.

| Feature or family                | Adds                                                                  |
|----------------------------------|-----------------------------------------------------------------------|
| `model`                          | Runtime model types without JSON Schema support                      |
| `model-schema`                   | Model types with JSON Schema support                                 |
| `runner`                         | Runner contract, model, and Taskvisor                                 |
| `cron`                           | IANA timezone calendars and recurring Taskvisor tasks                 |
| `core`                           | Desired-state supervisor and Taskvisor controller                     |
| `exec`                           | Base `solti-exec` namespace                                           |
| `exec-host-process`              | Low-level host-process policy                                         |
| `exec-subprocess`                | Subprocess runner and required lower layers                           |
| `exec-container`                 | Engine-neutral container runner                                       |
| `exec-containerd`                | Native containerd 2.x adapter                                         |
| `exec-seccomp`                   | Linux host-process seccomp renderer                                   |
| `control`                        | Podium pull client; enables `core`                                    |
| `control-tls`                    | HTTPS and custom roots for the control client                         |
| `observe`                        | Logging configuration                                                 |
| `observe-*`                      | Journald, log compatibility, or timezone refresh                      |
| `prometheus-base`                | Prometheus namespace and base contracts                               |
| `prometheus`                     | Runner and Taskvisor-controller metrics bundle                        |
| `prometheus-*`                   | Process, server, state, runner, or Taskvisor adapters                 |
| `prometheus-full`                | Every Prometheus adapter                                              |
| `taskvisor-*`                    | Forwarded Taskvisor integrations                                      |
| `tls`                            | Shared TLS and mTLS types                                             |
| `full`                           | Complete standard integration set                                     |

`exec-seccomp` provides the filter implementation.
Combine it with `exec-subprocess` to apply the filter to subprocess attempts.

`control` enables core; without `control-tls` it connects to plaintext endpoints only.

`full` compiles the native containerd adapter.
Container execution remains Linux-only.

## Examples

From a cloned checkout, start with the direct Task lifecycle:

```bash
cargo run -p solti --example task_subprocess \
  --features core,exec-subprocess
```

Names identify the boundary:

- `task_*` calls the in-process Task lifecycle directly;
- `agent_*` assembles an agent connected to Podium;
- `operations_*` composes metrics, logging, and maintenance.

### Task lifecycle

| Example                                                                  | Features                       | Result                                                |
|--------------------------------------------------------------------------|--------------------------------|-------------------------------------------------------|
| [task_cron.rs](crates/solti/examples/task_cron.rs)                       | `cron,core`                   | Calendar invocations, explicit cancellation, and shutdown |
| [task_chain.rs](crates/solti/examples/task_chain.rs)                     | `chain,core,exec-subprocess`   | Conditional steps with failure recovery               |
| [task_subprocess.rs](crates/solti/examples/task_subprocess.rs)           | `core,exec-subprocess`         | Output, reconciliation, terminal status, and history  |
| [task_custom_workload.rs](crates/solti/examples/task_custom_workload.rs) | `core,model-schema`            | Declared application-owned `TcpProbe` type and runner |
| [task_containerd.rs](crates/solti/examples/task_containerd.rs)           | `core,exec-containerd`         | Native containerd 2.x attempt; Linux runtime required |

### Podium agent

| Example                                                  | Features                  | Result                                              |
|----------------------------------------------------------|---------------------------|-----------------------------------------------------|
| [agent_podium.rs](crates/solti/examples/agent_podium.rs) | `control,exec-subprocess` | Pull from Podium, real subprocess, and live output |

The [Podium walkthrough](crates/solti/examples/podium/README.md) starts a local
control plane and agent, creates a task in the browser, and explains placement,
deployment, live logs, and observed run history.

### Operations

| Example                                                                    | Features                                                             | Result                                          |
|----------------------------------------------------------------------------|----------------------------------------------------------------------|-------------------------------------------------|
| [operations_prometheus.rs](crates/solti/examples/operations_prometheus.rs) | `core,exec-subprocess,prometheus,prometheus-server,prometheus-state` | Supervised `/metrics` with real runtime samples |
| [operations_observe.rs](crates/solti/examples/operations_observe.rs)       | `core,exec-subprocess,observe-timezone-sync`                         | Logging and supervised timezone maintenance     |

`agent_podium` stays active until Ctrl-C and needs a running Podium.

`operations_prometheus` serves `http://127.0.0.1:9090/metrics` until Ctrl-C.
Set `SOLTI_METRICS_ADDR` to use another listen address.

`task_containerd` requires Linux and an accessible containerd 2.x daemon for a real attempt.

## Development

Vendor the pinned protobuf contracts after a fresh checkout:

```bash
task proto/vendor
```

The task fetches the revision pinned in [`Taskfile.yml`](Taskfile.yml).
Vendored Protobuf source trees are ignored by Git and included in the published
`solti-control` crate. It generates Rust bindings into Cargo's
`OUT_DIR` at build time; those artifacts are never committed.

Run the workspace checks:

```bash
task ci/fmt
task ci/check
task ci/clippy
task ci/test
task ci/docs
task ci/audit
task ci/bench-check
task ci/package
```

`task ci/publish/dry-run` is a separate, non-gating workspace archive check.
Cargo stages the publishable workspace archives in a temporary registry and
verifies them together without uploading them.

The release order is declared in [`.github/crates.txt`](.github/crates.txt).
Component crates are published before the `solti` umbrella crate.

## Contributing

Issues and pull requests are welcome.
Start with the relevant crate README.

Read the architecture guides before changing the [model](crates/solti-model/ARCHITECTURE.md), [core](crates/solti-core/ARCHITECTURE.md), or [execution](crates/solti-exec/ARCHITECTURE.md) boundaries.
Read the [`solti-control` README](crates/solti-control/README.md) before changing the control-plane client.
Read the [observability guide](crates/solti-observe/README.md) when configuring SDK logging.

Read the [contributing guide](https://github.com/soltiHQ/.github/blob/main/CONTRIBUTING.md) before a large change.

If Solti helps your project, a GitHub star helps other Rust developers find it.

<br>

<p align="center">
  <a href="https://github.com/soltiHQ">
    <picture>
      <source media="(prefers-color-scheme: dark)" srcset="https://raw.githubusercontent.com/soltiHQ/.github/main/assets/word/solti-word-light.svg">
      <img src="https://raw.githubusercontent.com/soltiHQ/.github/main/assets/logo/solti-logo-dark.svg" alt="soltiHQ" height="84">
    </picture>
  </a>
</p>
