# solti-control

`solti-control` is the agent-side client of the Podium control plane in the pull model.
The agent long-polls `solti.agent.v1.AgentService` (Poll, Report, UploadLogs) and never listens on a port.

This crate holds the generated protocol code, the validated `ControlConfig`,
the `ControlError` type, the managed-by label helpers, and the uptime source.

## Configuration

```rust
use solti_control::ControlConfig;
use solti_model::{AgentCapabilities, AgentId};

fn config() -> Result<ControlConfig, Box<dyn std::error::Error>> {
    Ok(ControlConfig::builder(
        AgentId::new("agent-1")?,
        "Agent 1",
        "https://podium.example.com",
        AgentCapabilities::default(),
    )
    .build()?)
}
```

A bearer token requires an HTTPS endpoint unless `allow_insecure_token_transport` is set.

## Features

| Feature | Extension                       |
|---------|---------------------------------|
| `tls`   | Custom TLS roots for the client |

No feature is enabled by default.
