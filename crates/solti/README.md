# solti

Thin façade over the modular Solti SDK.

`solti` contains no runtime logic. It forwards features to component crates and
exposes each crate through its canonical namespace:

```rust
use solti::chain::ChainSpec;
use solti::core::SupervisorApi;
use solti::model::TaskSpec;
use solti::runner::RunnerRouter;
use solti::taskvisor::SupervisorConfig;
```

Default features are empty. Enable only the capabilities used by the binary:

```toml
[dependencies]
solti = { version = "0.0", features = ["chain", "control", "core", "exec-subprocess"] }
```

The `model` feature exposes runtime model types without JSON Schema dependencies.
Enable `model-schema` when the application generates schemas for those types.

The `cron` feature exposes `solti::cron` for IANA timezone schedules and recurring Taskvisor tasks.
Its invocation timeout is separate from the outer registration lifetime; see the [calendar guide](../../docs/cron-scheduling.md).

The `chain` feature exposes `solti::chain`. A Chain is one Task whose nested
workloads run sequentially, with exactly one active step. The outer Task owns
restart, timeout, cancellation, status, and history; steps do not have separate
Task lifecycles or per-step policies.

`exec-container` exposes the engine-neutral container runner.
`exec-containerd` adds the native containerd 2.x engine.
It does not add CRI or container network provisioning.

`control` exposes `solti::control`, the pull client of the Podium control plane; it enables `core`.
The agent opens every connection and listens on no control port.
Add `control-tls` for HTTPS endpoints and custom trust roots; without it the client connects to plaintext endpoints only.

`full` enables every production component integration. Direct dependencies on
component crates remain supported.

## Full Examples

These examples compose multiple component crates through the `solti` façade.
Each example has a Rust entry file.
Each file starts with a flow diagram and explains its runtime result.

Names identify the example boundary:

- `task_*` calls the in-process Task lifecycle directly;
- `agent_*` assembles an agent connected to Podium;
- `operations_*` composes metrics, logging, and maintenance integrations.

### Task Lifecycle

These examples call `SupervisorApi` directly.
They do not connect to a control plane.

| Example                                                         | Composition                               | Result                                                    |
|-----------------------------------------------------------------|-------------------------------------------|-----------------------------------------------------------|
| [`task_cron.rs`](examples/task_cron.rs)                         | cron + core + Taskvisor                    | Runs calendar invocations and cancels the supervised task |
| [`task_chain.rs`](examples/task_chain.rs)                       | model + runner + chain + core + exec      | Runs conditional steps and recovers a failed path         |
| [`task_subprocess.rs`](examples/task_subprocess.rs)             | model + runner + core + exec              | Runs a subprocess and observes output, state, and history |
| [`task_custom_workload.rs`](examples/task_custom_workload.rs)   | model + runner + core + Taskvisor         | Adds and executes an application-owned `TcpProbe` GVK     |
| [`task_containerd.rs`](examples/task_containerd.rs)             | model + runner + core + exec + containerd | Supervises one native containerd 2.x workload             |

Start with the local subprocess lifecycle:

```bash
cargo run -p solti --example task_subprocess \
  --features core,exec-subprocess
```

Run a conditional chain with a recovered failure:

```bash
cargo run -p solti --example task_chain \
  --features chain,core,exec-subprocess
```

Then inspect an application-defined workload:

```bash
cargo run -p solti --example task_custom_workload \
  --features core,model-schema
```

Run the native containerd 2.x path on Linux:

```bash
cargo run -p solti --example task_containerd \
  --features core,exec-containerd
```

`task_containerd` requires an accessible containerd 2.x daemon.
Environment variables select the socket, namespace, snapshotter, runtime, image, and network mode.

### Podium Agent

| Example                                       | Composition                       | Result                                                                   |
|-----------------------------------------------|-----------------------------------|--------------------------------------------------------------------------|
| [`agent_podium.rs`](examples/agent_podium.rs) | control + core + subprocess       | Pulls a real task from Podium; [walkthrough](examples/podium/README.md) |

```bash
cargo run -p solti --example agent_podium \
  --features control,exec-subprocess
```

The agent opens a plaintext gRPC connection to `http://127.0.0.1:50061` by default
(`SOLTI_PODIUM` overrides it) and listens on no port.
It continues running until Ctrl-C and needs a running Podium.

For a complete Podium workflow, use [`agent_podium`](examples/podium/README.md).
It includes an isolated Podium configuration, browser deployment, live output,
run history, and a safe 30-second subprocess demo.

### Operations

| Example                                                           | Composition                                         | Result                                               |
|-------------------------------------------------------------------|-----------------------------------------------------|------------------------------------------------------|
| [`operations_prometheus.rs`](examples/operations_prometheus.rs)   | Prometheus + runner + core + Taskvisor + subprocess | Serves and scrapes real runtime metrics over HTTP    |
| [`operations_observe.rs`](examples/operations_observe.rs)         | observe + core + Taskvisor + subprocess             | Logs routed work and supervised timezone maintenance |

Run the operations examples:

```bash
cargo run -p solti --example operations_prometheus \
  --features core,exec-subprocess,prometheus,prometheus-server,prometheus-state

cargo run -p solti --example operations_observe \
  --features core,exec-subprocess,observe-timezone-sync
```

`operations_prometheus` serves `http://127.0.0.1:9090/metrics` until Ctrl-C.
Set `SOLTI_METRICS_ADDR` to use another listen address.
