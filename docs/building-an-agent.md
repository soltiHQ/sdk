---
title: Build an agent
description: Assemble execution, desired-state runtime, the Podium control plane, and operations under one application-owned lifecycle.
---

# Build an agent

An SDK agent is an application binary that owns several connected services.
There is no facade call that starts every component or shuts down every external resource.
Choose the process you need, then retain the handles that own its lifetime.

## Assign the participants

| Participant | What it contributes | What the binary still owns |
|---|---|---|
| Model | Shared manifests, capabilities, identities, policies, and tokens | Application names, workload data, credentials, and desired changes. |
| Runner and exec or a custom runner | Routing and executable TaskRef construction | Registration order, backend configuration, platform authority, and backend cleanup handles. |
| Core | Resource storage, reconciliation, observation, and supervised work | When to start it, which limits/sinks/subscribers to install, and when to join shutdown. |
| Control | Outbound pull client: polls Podium for desired tasks, reports state, uploads logs through three embedded tasks | Podium endpoint, identity, token and TLS material, uptime epoch, sink installation, and starting the client. |
| Observe and Prometheus | Logger, producer adapters, collectors, exporter/maintenance tasks | Global initialization, shared registry, injection points, endpoint access, and service supervision. |
| TLS | Loaded identity and trust configuration | Certificate distribution, listener/client installation, and rotation/reload policy. |

## Assemble the runtime

The complete [Podium agent](../crates/solti/examples/agent_podium.rs) demonstrates
this composition:

1. Build a `RunnerRouter` and register the subprocess runner.
2. Retain the returned subprocess runner handle.
3. Build `ControlConfig` from the identity, the Podium endpoint and `router.capabilities()`, then create `Control`.
4. Start `SupervisorApi` with the router, `Control::state_sink` and `Control::output_sink`.
5. Wrap it in `Arc` and call `Control::start`.
6. On a signal, shut down core, then join the subprocess runner's finalizer.

```sh
cargo run -p solti --example agent_podium --locked --features control,exec-subprocess
```

The example opens a plaintext gRPC connection to `http://127.0.0.1:50061` and listens on no port.
It needs a running Podium; see its [walkthrough](../crates/solti/examples/podium/README.md).
Use [Connect an agent to Podium](control-plane.md) for configuration, tokens and TLS,
and [TLS and authentication](tls-and-authentication.md) before leaving loopback.

## Connect observations before starting work

Runner metrics belong in `BuildContext` before the router is consumed by core.
Taskvisor subscribers belong in `SupervisorApiBuilder::with_subscribers` before startup.
State/output persistence hooks also belong on that builder.
Core always installs its own observer separately.

A state collector can be attached after startup because it needs `supervisor.state()`.
The [Prometheus example](../crates/solti/examples/operations_prometheus.rs) uses
one shared registry for runner metrics, Taskvisor events, a core-state collector,
and the exporter. Creating independent registries would not combine their series.

Install process-wide logging once, before work that should emit through it.
`init_logger` does not automatically submit the timezone-maintenance task.
See [observability](observability.md) for the distinct producer and service lifetimes.

## Add maintenance as Embedded work

Timezone refresh and the Prometheus exporter can return or construct
Embedded work. Pass the matching manifest and TaskRef to
`create_embedded_task`. Enabling their features alone does not start them.
`Control::start` creates its own embedded tasks.

```mermaid
flowchart TB
accTitle: One agent with an outbound control path and supervised maintenance
accDescr: The application connects the control client and supervised maintenance to one core runtime; the control client pulls desired state from Podium and reports back.
Core["SupervisorApi"] --> Routed["Routed workload attempts"]
Core --> Maint["Embedded maintenance attempts"]
Core --> Control["Control embedded tasks"]
Control -->|"Poll, Report, UploadLogs"| Plane["Podium"]
Router["Registered runner capabilities"] --> Control
Maint --> Exporter["Prometheus exporter"]
Maint --> Zone["Timezone refresh"]
```

The diagram shows composition options, not a requirement to enable all of them.
Embedded resources, including the control tasks, consume core and Taskvisor resources.
The control client never touches tasks without its Podium store label.

## Separate readiness boundaries

| Observation | What it establishes |
|---|---|
| Listener bind succeeded | The local address was acquired. |
| `SupervisorApiBuilder::start` returned | Core and its owned runtime workers started. |
| Runner capabilities were read | Registered workload types, with schema fingerprints, and labels are available. |
| Maintenance manifest was committed | Desired state exists; its attempt may not have started. |
| Poll returned | Podium answered with a desired set; applying it is a separate step. |
| Report accepted | Podium received that report, not that a task succeeded. |

None of these alone proves every backend, dependency, remote route, or future
workload is ready. The application defines its service readiness contract.

## Own shutdown across services

The Podium example retains errors from its run, core shutdown, and subprocess
finalization separately. It attempts both cleanup steps before propagating the
earlier error. That prevents an early `?` from skipping the later cleanup call.

Core shutdown also stops the embedded control tasks, which hold only a weak reference to the supervisor.
For an application that serves its own long-lived watch or output connections, the server drain
and core stream closure need coordination: stopping new intake does not close existing streams.
The server's connection policy and outer shutdown deadline belong to the binary.

Core shutdown cancels supervised work and drains its configured persistence
dispatchers. A backend finalizer, an external container daemon, and an
application-owned database or listener have separate owners.
Do not infer that a Task's terminal phase or dropping the last local variable
joins all those lifetimes.

See [cancellation and shutdown](cancellation-and-shutdown.md),
[subprocess cleanup](subprocesses.md), and [production boundaries](production-boundaries.md).

Source: [core builder](../crates/solti-core/src/supervisor/builder.rs),
[Podium assembly](../crates/solti/examples/agent_podium.rs),
[logging assembly](../crates/solti/examples/operations_observe.rs), and
[metrics assembly](../crates/solti/examples/operations_prometheus.rs).
