# Solti SDK

Build a local worker or a managed agent with Rust 1.100.1 and Tenure. Version
`0.1.0` starts a new API line. Existing `0.0.x` applications require an explicit
migration.

[Development plan (RU)](docs/plan.md) · [Architecture](docs/architecture.md) ·
[Processes](crates/solti-process/README.md) ·
[Podium protocol](crates/solti-podium/README.md)

## Start locally

Cargo downloads [Tenure 0.0.6](https://crates.io/crates/tenure/0.0.6) from
crates.io. The optional Unix adapters target macOS and Linux.

```sh
cargo run --locked -p solti --example local
cargo run --locked -p solti --features process --example probe
cargo run --locked -p solti --features agent --example agent
cargo run --locked -p solti --features agent,tracing --example agent_errors
task ci/consumer
```

For local development, point your application at the facade. Once version
`0.1.0` is published, use `solti = "0.1.0"` for the crates.io dependency.

```toml
[dependencies]
solti = { path = "../sdk/crates/solti" }
tokio = { version = "1", features = ["macros", "rt", "time"] }
```

```rust
use solti::{Context, Runtime};

async fn double(_: Context, n: u32) -> std::io::Result<u64> {
    Ok(2 * u64::from(n))
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let runtime = Runtime::new()?;
    let job = runtime.submit("sample", double, 21)?;
    let result = job.await;
    runtime.shutdown(std::time::Duration::from_secs(1)).await;
    assert_eq!(result.result?, 42);
    Ok(())
}
```

With the `agent` feature the same function can be registered using
`catalog.command("double", 1, double)?`. Use `catalog.resource` for idempotent
convergence. The [agent example](crates/solti/examples/agent.rs) demonstrates
both modes and repairs simulated drift without a control plane. The
[error reporting example](crates/solti/examples/agent_errors.rs) uses
`ctx.emit()` and `tracing` to log a simulated disk error to stderr. The JSON
receipt on stdout includes `"failure":"application"` and the public
`"application_code":"disk_full"`. The diagnostic stays local.

## Agent guarantees

- **Admission and result.** A receipt can still say `running`. Use
  [`dispatch_and_wait`](crates/solti-agent/README.md#admission-and-results) to
  wait for completion and managed cleanup. A command ID prevents another
  execution only while the agent retains the record. Use an application key to
  deduplicate external effects across crashes and eviction.
- **Concurrency.** An attempt holds one slot through registered process and
  container cleanup. Its timeout starts after acquiring the slot. Cleanup can
  outlast the timeout or stop grace. Check `is_saturated()` for occupied slots
  and `is_ready()` for local admission.
- **Delivery.** The
  [standalone HTTPS worker](crates/solti-podium/README.md#reliability-and-limits)
  retries network and protocol failures by default while accepted work runs. A
  pending report blocks further pulls, including remote cancellation. A failed
  state save closes admission.
- **Diagnostics.** Inspect
  [input and configuration errors](crates/solti-agent/README.md#local-diagnostics)
  locally. Podium rejections carry a stable code. Enable `tracing` and install a
  subscriber for
  [connection failures and recovery](crates/solti-podium/README.md#local-diagnostics).
- **Output.** [Live logs](crates/solti-observe/README.md#live-output) use
  bounded queues and can be lost. Read command results through the agent.
  Configure a [persistent store](crates/solti-agent/README.md#recovery) for
  recovery after restart.
- **SQLite upgrades.** The first successful save automatically upgrades an
  existing v1 database to v2. This can happen during agent startup. Read the
  [migration and rollback notes](crates/solti-storage/README.md#sqlite-upgrades)
  before deploying to an existing store.

## Choose an entry point

Use `solti-runtime` directly for a worker that needs only Tenure and typed
workloads. The `solti` facade also exposes `observe` and `metrics` even with
`default-features = false`. The [three independent consumers](examples/consumer)
use a separate Cargo workspace. Run `task ci/consumer` to build each application
with its own features. [Documents](examples/consumer/documents/src/main.rs) uses
the runtime alone. [Inventory](examples/consumer/inventory/src/main.rs) uses a
locally registered command and a typed receipt.
[Probe](examples/consumer/src/main.rs) schedules an inline two-step check with a
shared cancellation context.

| Crate | Facade feature | Public API |
| -- | -- | -- |
| [solti-runtime](crates/solti-runtime) | built in | `Runtime::submit`, `submit_with_timeout`, `task`, `Workload`, `Context` |
| [solti-runner](crates/solti-runner) | `runner` | `Runner::submit`, `Admission`, `Job::wait` |
| [solti-process](crates/solti-process) | `process` | `Command`, `Allowlist`, `Local`, `Executor`, `process::run_with` and `inspect_with` |
| [solti-cron](crates/solti-cron) | `cron` | `Cron::next_after` and `tick` in UTC |
| [solti-runtime](crates/solti-runtime/src/workflow.rs) | `workflow` | `workflow::then(first, second)` as a workload |
| [solti-container](crates/solti-container) | `container` | `Engine::allow`, `Engine::run_until`, `container::run` with an agent context |
| [solti-model](crates/solti-model) | `model` | `Request`, `Status::decode_output` and validated IDs |
| [solti-agent](crates/solti-agent) | `agent`, `schema` | `Catalog`, `Agent::dispatch_and_wait`, `Store` and local authorization |
| [solti-storage](crates/solti-storage) | `storage`, `sqlite` | `FileStore` and `SqliteStore` |
| [solti-secrets](crates/solti-secrets) | `secrets` | `Provider::load`, `File`, `Env`, `Secret` |
| [solti-cli](crates/solti-cli) | `signal` | Unix `cli::shutdown_signal` |
| [solti-cli](crates/solti-cli) | `cli` | `Cli::run_with`, `read_json` and `signal` |
| [solti-observe](crates/solti-observe) | built in | `observe::output`, `History`, `Observer` |
| [solti-tracing](crates/solti-tracing) | `tracing`, `json-logs`, `journald` | `logging::Logger` and `logging::Events` |
| [solti-prometheus](crates/solti-prometheus) | `prometheus` | `metrics::Prometheus` with a private registry |
| [solti-opentelemetry](crates/solti-opentelemetry) | `opentelemetry` | `metrics::OpenTelemetry` with an application meter |
| [solti-podium](crates/solti-podium) | `podium`, `http` | `Transport`, `Session`, optional registration and HTTPS |
| [solti-tls](crates/solti-tls) | `tls` | `ClientTls`, roots and optional client `Identity` |
| [solti-test](crates/solti-test) | `test-util` | `TestContext`, `Recorder`, `MockWorkload`, `MockExecutor` with `process` |

Applications own Tokio, external services and credentials. A local command
template authorizes its entire executable and fixed argument list. Expose only
typed, validated inputs to remote callers. Keep operation selection, paths,
environment and permissions within the host's trust boundary.

### Signals and inline workflows

On Unix, enable `signal` to call `solti::cli::shutdown_signal()` without pulling
in the command parser. Enable `cli` if you also need `Cli` or `read_json`. The
`workflow` feature keeps the existing `solti::workflow::{then, Error}` imports.

If you depend on individual crates, update the following direct dependencies.

- With `solti-cli` and `default-features = false`, add `features = ["commands"]`
  to keep argument parsing and JSON configuration. The default configuration
  already includes `commands`.
- Replace `solti-workflow` with `solti-runtime`, enable its `workflow` feature
  and change imports from `solti_workflow::{then, Error}` to
  `solti_runtime::workflow::{then, Error}`.

## Check a standalone worker

[worker.rs](crates/solti/examples/worker.rs) uses the same preparation function
for validation and service mode. A local JSON configuration contains `url` (an
HTTPS base URL) and `token_file` (an absolute path to an owner-controlled
one-line token file, mode 0600). Use a dummy token for an offline check.

```sh
cargo run --locked -p solti --features cli,http,secrets --example worker -- check-config --config /path/to/worker.json
```

`check-config` validates local settings. `capabilities` lists operations. Both
exit before any exchange. `agent` (alias `run`) requires a compatible server.
The proposed Podium contract is local to this SDK.

## Verification

```sh
task ci
task ci/rust/audit
cargo doc --locked --workspace --all-features --no-deps
```

Use Task 3.53.1 or newer, Git, Docker and jq. The first run downloads the
[pinned Taskfiles](Taskfile.yml) and container images. The Rust image follows
`rust-toolchain.toml` and includes Clippy, rustfmt and cargo-audit.

`task ci` runs the Markdown and Rust formatters in check mode, Clippy, tests
with and without optional features, API documentation, and the SDK checks.
`task ci/sdk` runs the isolated feature builds, examples, external consumers and
package listing. HTTPS tests bind a temporary loopback port. Process tests run
Unix commands inside the container. No Podium server or external credentials are
required. Run `task ci/rust/audit` separately to check dependencies against the
RustSec advisory database.

## Publishing the SDK

Use one version for every SDK crate and its internal dependencies. Run
`task ci/check` to check the order in [.github/crates.txt](.github/crates.txt),
including optional dependencies. Run `task ci/publish/dry-run` to package and
build all crates together without uploading. The dry run allows local edits.

A matching `v<version>` tag on a commit in `main` triggers the
[release workflow](.github/workflows/tag-publish.yml). It verifies the versions
and publishes the crates in file order, with `solti` last.
