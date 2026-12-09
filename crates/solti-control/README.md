# solti-control

`solti-control` is the agent-side client of the Podium control plane in the pull model.
The agent long-polls `solti.agent.v1.AgentService` (Poll, Report, UploadLogs) and never listens on a port.

## Start here

1. `ControlConfig::builder(...).build()` validates the settings.
2. `Control::new(config, uptime)` creates the client; it connects nothing.
3. Pass `control.state_sink()` and `control.output_sink()` to `SupervisorApi::builder`
   (`with_state_sink`, `with_output_sink`) before it starts.
4. `control.start(&api).await` creates the embedded tasks `solti-control-poll`,
   `solti-control-report` and `solti-control-logs`.

`MonotonicUptime` is the stock `UptimeSource`.
`managed_by_value` and `store_of` read and write the `solti.io/managed-by` label (`podium.<store_id>`).

```rust,no_run
use std::sync::Arc;

use solti_control::{Control, ControlConfig, MonotonicUptime};
use solti_core::SupervisorApi;
use solti_model::AgentId;
use solti_runner::RunnerRouter;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let router = RunnerRouter::new();
    let config = ControlConfig::builder(
        AgentId::new("agent-1")?,
        "Agent 1",
        "https://podium.example.com",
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
    Ok(())
}
```

The example connects to an `https://` endpoint, which needs the `tls` feature.
The agent opens every connection and listens on no port.
A bearer token requires an HTTPS endpoint unless `allow_insecure_token_transport` is set.
Tasks labeled by the agent's Podium store are reconciled; unlabeled tasks are never touched;
tasks of another store are kept as orphans until Podium sends `purge_orphans`.

## Features

| Feature | Extension                                            |
|---------|------------------------------------------------------|
| `tls`   | HTTPS endpoints, with platform roots or custom roots |

No feature is enabled by default.
Any `https://` endpoint needs `tls`, with or without custom roots;
without it `Control::new` refuses the endpoint with `InvalidConfig`.
