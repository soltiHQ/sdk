---
title: Connect an agent to Podium
description: Pull desired state, report status and upload logs through the outbound solti-control client.
---

# Connect an agent to Podium

`solti-control` connects one agent to the Podium control plane in the pull model.
The agent opens every connection to Podium and listens on no control port.
The client long-polls `solti.agent.v1.AgentService` for the desired task set, reports observed state, and uploads task logs.
It runs as three embedded tasks inside the agent's own supervisor.

```text
Agent ── Poll (long-poll) ───► Podium   desired task set
Agent ── Report ─────────────► Podium   task states and runs
Agent ── UploadLogs ─────────► Podium   task output
```

| Value | Owner and purpose |
|-------|-------------------|
| `ControlConfig` | `solti-control` captures endpoint, identity, metadata, token, TLS and timing settings. |
| `AgentId` | The application assigns a stable identity and owns its uniqueness. |
| `AgentCapabilities` | The runner router describes the routed workload types this agent exposes, each with the fingerprint of its schema. |
| `UptimeSource` | The application chooses the uptime epoch; `MonotonicUptime` starts at construction. |
| `Control` | The client. It supplies the sinks that observe the supervisor and starts the embedded tasks. |

## Select features

No `solti-control` feature is enabled by default.
Without the `tls` feature the client connects to plaintext `http://` endpoints only.
An `https://` endpoint needs `tls`, with or without custom trust roots.

| Need | Direct crate features | `solti` facade feature |
|------|-----------------------|------------------------|
| Plaintext gRPC to Podium | `solti-control` | `control` |
| HTTPS, platform or custom trust roots | `solti-control/tls` | `control-tls` |
| Supervisor and runners | `solti-core`, `solti-runner` | `core`, `runner` |

## Wire the client into the supervisor

Create `Control` before the supervisor, install its two sinks in the supervisor builder, then start it with the built supervisor:

```rust
use std::sync::Arc;

use solti_control::{Control, ControlConfig, MonotonicUptime};
use solti_core::SupervisorApi;
use solti_model::AgentId;
use solti_runner::RunnerRouter;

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

`ControlConfig::builder` takes the agent identity, a display name, the Podium gRPC endpoint, and an explicit capability snapshot.
`Control::new` validates the endpoint and builds the client; it connects nothing.
`Control::start` creates the embedded tasks `solti-control-poll`, `solti-control-report` and `solti-control-logs` in the supervisor.
The tasks hold a weak reference to the supervisor, which owns them.
Shut the application down through the supervisor as usual; its shutdown stops the tasks.

Every failed call is retried with backoff.
A `google.rpc.RetryInfo` delay on a refused call holds the next call of that kind.
A failed call logs a warning with its status, such as a refused token or a failed connection; an `Unavailable` or `ResourceExhausted` refusal that holds the next call logs at debug.
The first Poll that Podium answers, and the first after a failed Poll, logs `registered with the control plane` at info with `store_id` and `revision`; an attempt that only waits out a hold never does.
A successful connection to Podium is not a readiness check of any workload.

## Authenticate with a token

The agent authenticates with a bearer token only.
Set it with `with_token`:

```rust
use solti_control::{ControlConfig, ControlConfigBuilder};
use solti_model::{AgentCapabilities, AgentId, Token};

fn with_credentials(
    capabilities: AgentCapabilities,
) -> Result<ControlConfigBuilder, Box<dyn std::error::Error>> {
    Ok(ControlConfig::builder(
        AgentId::new("agent-1")?,
        "Agent 1",
        "https://podium.example.com",
        capabilities,
    )
    .with_token(Token::new("token-from-podium")?))
}
```

The binary supplies the token; this function does not choose or load a secret.
A token requires an HTTPS endpoint by default, and `build` refuses a token over plaintext.
`allow_insecure_token_transport()` is the explicit escape hatch for a controlled development or loopback endpoint.
`Control::new` then logs a warning.
Plaintext without a token remains supported.

## Use custom TLS roots

Enable `control-tls` (`solti-control/tls`) and pass `ClientTlsConfig` through `with_tls`:

```rust
use solti_control::{ControlConfig, ControlConfigBuilder};
use solti_model::{AgentCapabilities, AgentId};
use solti_tls::{ClientTlsConfig, TrustRoots};

fn private_roots(
    capabilities: AgentCapabilities,
) -> Result<ControlConfigBuilder, Box<dyn std::error::Error>> {
    Ok(ControlConfig::builder(
        AgentId::new("agent-1")?,
        "Agent 1",
        "https://podium.internal.example",
        capabilities,
    )
    .with_tls(ClientTlsConfig::new(TrustRoots::from_pem_file(
        "/etc/solti/tls/podium-ca.crt",
    ))))
}
```

Custom TLS requires an `https` endpoint.
Without `with_tls`, an `https` endpoint uses the platform roots.
The agent authenticates by token only: `build` refuses a `ClientTlsConfig` that carries a client identity.
File sources are read when the client is created; replacing a PEM file does not update a running client.
See [TLS and authentication](tls-and-authentication.md).

## Mark tasks with the Podium store label

Podium marks every task it manages with the label `solti.io/managed-by`, whose value is `podium.<store_id>`.
`managed_by_value` builds that value and `store_of` reads the store from a task's labels:

```rust
use solti_control::{MANAGED_BY_LABEL, managed_by_value, store_of};
use solti_model::Labels;

fn store_of_task(labels: &Labels) -> Option<String> {
    debug_assert_eq!(MANAGED_BY_LABEL, "solti.io/managed-by");
    debug_assert_eq!(managed_by_value("main"), "podium.main");
    store_of(labels).map(str::to_owned)
}
```

## Reconcile and orphaned tasks

Each Poll carries the store and revision the agent applied last.
Podium answers with the desired set and its store only when the store or the revision moved past them; otherwise the answer carries no set and the agent keeps what it applied.
The client reconciles only tasks labeled by the agent's current Podium store: it creates, updates and deletes them to match the set.
Tasks without the label are never touched, so tasks the application runs itself stay under its own control.
Tasks labeled by another store are orphans.
The client keeps them until Podium sends `purge_orphans`, so switching an agent to a new store does not stop work by itself.
Poll holds on the server for up to 25 seconds ([`POLL_WAIT_MS`](../crates/solti-control/src/config.rs)).

## Reports and logs

| Stream | When it is sent | Bounds |
|--------|-----------------|--------|
| Report (changes) | About every second, when a task state changed | `report_interval_ms`, at most 60 s |
| Report (full) | Every 5 minutes; after start; after the first answered Poll that follows a failed one; after a failed Report; after every applied desired state | `full_report_interval_ms` |
| Logs | About every second, or when 256 KiB are buffered | `log_flush_interval_ms` at most 60 s; `log_flush_bytes` |

Reports start after the first desired state is applied.
A report that was never confirmed goes back to the buffer.
A full report after every applied desired state lets Podium check every task against the new revision at once.
A desired task the agent refused is reported with its apply error in every report that names it, never with the status of an older incarnation still running under that name.

Logs come from the supervisor's output sink.
The buffer holds at most 8 MiB, measured by encoded record size (`log_buffer_bytes`).
When it is full, the oldest records are dropped first, and the loss is reported to Podium as `Lagged`.
Output the supervisor's output sink drops when its own queue is full reaches the buffer as `Lagged` too, and is uploaded the same way.
One upload is at most 1 MiB encoded; records cut off go first in the next one.

Tune the intervals through the builder:

```rust
use solti_control::{ControlConfig, ControlConfigBuilder};
use solti_model::{AgentCapabilities, AgentId};

fn tuned(
    capabilities: AgentCapabilities,
) -> Result<ControlConfigBuilder, Box<dyn std::error::Error>> {
    Ok(ControlConfig::builder(
        AgentId::new("agent-1")?,
        "Agent 1",
        "http://127.0.0.1:50061",
        capabilities,
    )
    .connect_timeout_ms(3_000)
    .report_interval_ms(2_000)
    .full_report_interval_ms(600_000)
    .log_flush_interval_ms(2_000)
    .log_flush_bytes(131_072)
    .log_buffer_bytes(4 * 1024 * 1024))
}
```

`build` rejects a zero interval or size, a report or log flush interval above 60 seconds, and a flush size above the buffer size.

## Limits and boundaries

- `solti-control` is a client. It does not host Podium, store specs or serve an API.
- The agent exposes no task API through it; Podium reaches the agent only through the connections the agent opens.
- Capabilities are an explicit snapshot taken when the config is built. Rebuild the client and restart the agent after the runner set changes.
- Delivery of desired state is not successful execution; read task state and run history for outcomes.
- Output reaches Podium only while the agent is connected and within the 8 MiB buffer.
- A Poll request without schemas must fit the 256 KiB request budget; `Control::new` returns `InvalidConfig` otherwise.

See [building an agent](building-an-agent.md) for the complete runnable assembly and the Podium walkthrough in [`examples/podium`](../crates/solti/examples/podium/README.md).
Source: [client](../crates/solti-control/src/control.rs), [config](../crates/solti-control/src/config.rs), [uptime](../crates/solti-control/src/uptime.rs).
