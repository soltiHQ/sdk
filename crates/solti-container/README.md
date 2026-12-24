# solti-container

Run fixed host-approved operations with a local Docker-compatible CLI. This adapter uses `solti-process` for subprocess ownership, deadlines, output bounds and redaction. It uses no supervisor or control-plane transport.

In an agent handler, call `solti::container::run(&ctx, &engine, "check").await`
to register removal with the attempt. A replacement waits for confirmed
removal even when the handler exceeds its deadline. Direct `Engine` calls
have no agent context. Use `engine.drain()` when shutting them down.

## Register before serving requests

```rust
use solti_container::{Engine, Error, Limits, Template};

fn configure(image: &str) -> Result<Engine, Error> {
    let mut engine = Engine::new("/usr/bin/docker", 4)?;
    let limits = Limits {
        milli_cpus: 500,
        pids: 32,
        ..Limits::default()
    };
    engine.allow(
        "check",
        Template::new(image).args(["check"]).limits(limits),
    )?;
    Ok(engine)
}

async fn check(engine: &Engine, stop: impl Future<Output = ()>) -> Result<bool, Error> {
    let result = engine.run_until("check", stop).await?;
    Ok(result.status.success() && !result.truncated && result.stdout == b"ok\n")
}

fn main() -> Result<(), Error> {
    // Only registration runs here. Configure an actual preloaded digest on the host.
    let _engine = configure(&format!("registry.example/tools@sha256:{}", "a".repeat(64)))?;
    Ok(())
}
```

Only an exact local operation name comes from a caller. Keep the executable, environment, image and its arguments under host control. Share one configured `Engine` through `Arc` to share its budget. CLI environment starts empty. Set any required local `HOME`, `DOCKER_CONFIG` or daemon address with `Engine::env`. Keep credentials out of arguments, templates and captured output.

## Engine contract

- [Create](https://docs.docker.com/reference/cli/docker/container/create/) pins the image by SHA-256 digest and disables pulls, networking, restart, health checks, daemon logging and Linux capabilities. The command requests a read-only root filesystem, no new privileges, non-root numeric user and group, and CPU, memory, swap and PID limits. No caller can request mounts or extra runtime flags.
- Only a successful create with one full lowercase 64-digit hexadecimal ID permits [attached start](https://docs.docker.com/reference/cli/docker/container/start/). The operation timeout covers that invocation. Output capture retains 64 KiB per stream with a 16 KiB raw line limit. `Template::redact` suppresses matching lines. The attached streams may include CLI diagnostics.
- Inspect checks for an exited container and obtains its exit code. An unsuccessful container exit remains in `Output.status` for the application to classify. An inconsistent CLI error or a running container fails the invocation.
- Cancellation and attachment failures trigger a [stop](https://docs.docker.com/reference/cli/docker/container/stop/) with a five-second grace. The adapter then requests [forced removal](https://docs.docker.com/reference/cli/docker/container/rm/) with anonymous-volume cleanup by full ID, even after a failed stop. A successful invocation also waits for removal.
- If removal fails, the owner retries once with the same full ID. A successful retry preserves the workload result. If both attempts fail, the owner returns `Error::Cleanup` and blocks new admissions.
- Each control command has a separate 15-second execution timeout, followed by process cleanup. Cancellation during creation waits for a verified ID. Once attachment completes, inspection and cleanup continue independently of cancellation.
- Dropping the caller requests cancellation. The owner retains the slot until cleanup completes. Stop admissions and await `engine.drain()` while Tokio is alive. Inconclusive removal of a verified ID records the generated name in `engine.unresolved()` and closes admission. Verify daemon state before replacing this engine. The adapter never deletes by an unverified name.

## Failed creation

An unconfirmed create returns `Error::Create` with its generated name.
The engine never starts that object. The next invocation uses a fresh name.
Both `drain()` and `unresolved()` track removal only after a verified ID.
A delayed request can leave an unstarted object even after a successful drain.
These objects can accumulate beyond the number of active slots.

Every create sets `io.solti.managed=true`. Inspect candidates on the host with
`docker ps -a --filter label=io.solti.managed=true --filter status=created`.
The results can include objects from another engine and active creates awaiting
start. Verify ownership and inactivity independently before cleanup.

## Operational limits

The daemon and image are trusted. Use an appropriately isolated host or dedicated, restricted daemon. An image may declare writable volumes. Kernel resource enforcement, daemon logging behavior and support for flags depend on daemon configuration. Review them on each deployment target. A production daemon test must verify limits, process termination, attachment and removal on that target.

A process crash, runtime teardown or unavailable daemon can leave containers behind. Recovery names live in memory. Reconcile potential orphans against a host-owned inventory on restart. The `solti-` name prefix alone does not prove ownership.

## Testing

`cargo test -p solti-container` runs the [CLI fixtures](tests/fixture.rs) and documentation examples without contacting a daemon. The disposable executable checks argument boundaries, cancellation, cleanup, exit status and ambiguous failure paths.

The [local Docker acceptance test](tests/engine.rs) is ignored by default. It creates real containers on the configured daemon and requests removal after each run. Use an isolated Linux-container daemon with the required resource controls. Set these environment variables before opting in.

| Variable | Required value |
| --- | --- |
| `SOLTI_DOCKER` | Absolute path to the Docker CLI executable |
| `DOCKER_HOST` | A reachable Docker daemon endpoint, such as a local Unix socket |
| `SOLTI_BUSYBOX_IMAGE` | An already-loaded, trusted BusyBox-compatible image by `repository@sha256:<64 lowercase hex digits>`, able to run `id -u` and `sleep 30` |

```sh
cargo test --locked -p solti-container --test engine -- --ignored --exact real_engine_runs_and_removes_after_timeout
```

The test checks the default UID 65534, the deadline on a sleeping container, completion of cleanup and an empty unresolved-name list. It does not pull images or verify every kernel resource limit.
