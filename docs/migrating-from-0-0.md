---
title: Migrate from 0.0.9 to 0.0.10
description: Replace the inbound Task API and outbound discovery of 0.0.9 with the pull-model solti-control client, and update facade features and metrics.
---

# Migrate from 0.0.9 to 0.0.10

0.0.10 moves the agent-to-Podium connection to the pull model.
The agent used to serve a Task API (`solti-api`) and advertise its address to Podium with heartbeats (`solti-discover`).
It now opens a gRPC connection to Podium and long-polls for its desired tasks, reports their state, and uploads their output (`solti-control`).
The agent listens on no control port.
There is no compatibility layer: the removed crates, features and names are gone, and code that uses them no longer compiles.

Read [Connect an agent to Podium](control-plane.md) first; this page maps the old names to the new ones.
The agent needs a Podium that serves the gRPC `solti.agent.v1.AgentService`.

## Removed items

| 0.0.9 | 0.0.10 |
|---|---|
| Crate `solti-api` (HTTP and gRPC Task API, `ApiHandler`, `SupervisorApiAdapter`, `HttpApi`, `GrpcApi`, auth hooks, `API_VERSION`) | Removed with no inbound replacement. Podium pulls through `solti-control`. An application that needs its own inbound API builds it on `SupervisorApi` |
| Crate `solti-discover` (`sync`, `DiscoverConfig`, `DiscoveryTransport`, `ControlPlaneEndpoint`, heartbeats) | `solti-control`: `ControlConfig`, `Control` |
| `AgentEndpoint`, `AgentEndpointType` | Removed: the agent advertises no address, because Podium never calls it |
| `solti_discover::MonotonicUptime`, `UptimeSource` | `solti_control::{MonotonicUptime, UptimeSource}` |
| `DiscoverConfigBuilder::with_token`, `allow_insecure_token_transport`, `with_tls` | `ControlConfigBuilder::{with_token, allow_insecure_token_transport, with_tls}`. A client identity is refused: the agent authenticates by token only |
| `solti_discover::sync(config, uptime)` returning a manifest and `TaskRef` | `Control::new(config, uptime)`, then `Control::start(&api)`, which creates the embedded tasks itself |
| Facade features `api`, `api-core-adapter`, `api-grpc`, `api-grpc-tls`, `api-http` | Removed |
| Facade features `discover`, `discover-grpc`, `discover-grpc-tls`, `discover-http`, `discover-http-tls`, `discover-tls` | `control` (plaintext), `control-tls` (HTTPS and custom roots) |
| Facade namespaces `solti::api`, `solti::discover` | `solti::control` |
| Facade features `prometheus-api`, `prometheus-discover`; `solti-prometheus` features `api`, `discover` | Removed |
| `PrometheusApiMetrics`, `PrometheusDiscoverMetrics` | Removed with the producers they adapted |
| Metrics `solti_api_*` and `solti_discover_*` | Removed. `solti_runner_*`, `solti_taskvisor_*` and `solti_core_tasks_by_phase` are unchanged |
| Examples `agent_http`, `agent_grpc`, `agent_grpc_mtls`, `agent_http_discovery`, and `solti-prometheus`'s `adapter_metrics` | Removed. `agent_podium` is now a gRPC agent that uses `Control` |
| `SOLTI_CONTROL_PLANE`, `SOLTI_AGENT_ADDR`, `SOLTI_AGENT_ADVERTISE_URL` in `agent_podium` | `SOLTI_PODIUM` (the gRPC endpoint); `SOLTI_AGENT_TOKEN` is optional |

## Replace discovery with `Control`

Discovery returned a manifest and a `TaskRef` that the application submitted to core.
`Control` is created before the supervisor, observes it through two sinks, and is started with the built supervisor:

```rust
use std::sync::Arc;

use solti::{
    control::{Control, ControlConfig, MonotonicUptime},
    core::SupervisorApi,
    model::AgentId,
    runner::RunnerRouter,
};

async fn connect(router: RunnerRouter) -> Result<Arc<SupervisorApi>, Box<dyn std::error::Error>> {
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
    Ok(api)
}
```

The endpoint is Podium's gRPC address, not a discovery URL, and there is no advertised agent endpoint.
The settings that had a discovery equivalent keep their meaning: identity, name, metadata, capabilities, token, TLS roots, connect timeout.
There is no heartbeat interval: Podium sees the agent alive by its Polls, each held on the server for up to 25 seconds, so liveness follows the Poll cadence.
`ControlConfigBuilder` adds `report_interval_ms` and `full_report_interval_ms`, which set how often task state is reported, and `log_flush_interval_ms`, `log_flush_bytes` and `log_buffer_bytes` for log upload.
The embedded tasks are named `solti-control-poll`, `solti-control-report` and `solti-control-logs`.

## Feature changes

| If 0.0.9 enabled | Enable in 0.0.10 |
|---|---|
| `api-core-adapter`, `api-http` or `api-grpc` for a Podium-managed agent | `control` |
| `discover-http` or `discover-grpc` | `control` |
| `discover-http-tls` or `discover-grpc-tls` | `control-tls` |
| `api-grpc-tls` | Nothing: server TLS conversion for tonic is gone with `solti-api`. `solti-tls` itself is unchanged |
| `prometheus-api` or `prometheus-discover` | Nothing: remove it |

`control` enables `core`.
Without `control-tls` the client connects to plaintext `http://` endpoints only, and `Control::new` refuses an `https://` endpoint with `InvalidConfig`.
`full` now includes `control-tls` and no longer includes the removed features.

## What changes at run time

- The agent opens the connection; Podium no longer connects to the agent, so no inbound port, address or route needs to be reachable.
- Podium marks the tasks it manages with the label `solti.io/managed-by: podium.<store_id>`. Tasks without that label are never touched. Tasks of another store are kept until Podium sends `purge_orphans`.
- Output reaches Podium through the control client's log upload, not through a Task API stream. It is bounded: 8 MiB of encoded records, oldest dropped first and reported as `Lagged`.
- A bearer token requires an HTTPS endpoint unless `allow_insecure_token_transport` is set.

See [TLS and authentication](tls-and-authentication.md) for credentials and trust roots.

## Build and dependency notes

- Remove `solti-api` and `solti-discover` from `Cargo.toml`. Add `solti-control`, or the `control` facade feature.
- The workspace version is `0.0.10`. Keep the `solti-*` crates on one version.
- `solti-prometheus` no longer depends on `solti-api` or `solti-discover`.
- `solti-control` vendors the `solti/task` and `solti/agent` protobuf contracts and generates its bindings at build time; run `task proto/vendor` after a fresh checkout.
