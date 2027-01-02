# solti-cli

A common command line for application-owned agents. The crate does not start a runtime, register workloads or depend on a control-plane API.

On Unix, enable `signal` on the `solti` facade or disable default features
on `solti-cli` to use shutdown signals alone. Call `shutdown_signal()?` inside
Tokio before starting the agent. It registers SIGINT and SIGTERM immediately
and returns a future that completes on either signal.

The facade's `cli` feature and this crate's default `commands` feature include
`Cli`, `read_json` and `MAX_CONFIG_BYTES`. If you disabled default features
and use these items, enable `commands` explicitly.

```rust,no_run
use std::{io, path::Path};
use serde::Deserialize;
use solti_cli::{Cli, read_json};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    operations: Vec<String>,
}

fn prepare(path: &Path) -> io::Result<Config> {
    let config: Config = read_json(path)?;
    if config.operations.is_empty() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(config)
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> io::Result<()> {
    Cli::parse_with_version(env!("CARGO_PKG_VERSION"))
        .run_with(
            prepare,
            |_| Ok(()),
            |cfg| {
                for name in cfg.operations {
                    println!("{name}");
                }
                Ok(())
            },
            |cfg| async move { serve(cfg).await },
        ).await
}

async fn serve(_cfg: Config) -> io::Result<()> {
    solti_cli::shutdown_signal()?.await;
    Ok(())
}
```

Each configured mode takes `--config PATH` and calls the same preparation function exactly once. Keep preparation read-only. Validate the actual application schema and construct local dependencies here. Use `read_json` for a regular file of up to 1 MiB or supply another parser. Avoid storing secrets in the configuration itself.

| Invocation | Action |
| --- | --- |
| `check-config --config PATH` | Validate and run the check callback |
| `capabilities --config PATH` | Run the local discovery callback |
| `agent --config PATH` or `run --config PATH` | Start the application |
| `version`, `--version`, `-V` | Show the application name and version, without preparation |

Version queries require `parse_with_version`. The shorter `parse().run(prepare, check, serve)` form has no version flag and uses the check callback for discovery.
