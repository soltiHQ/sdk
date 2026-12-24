# solti-agent

Register typed operations in a local catalog and run them with Tenure on Tokio.
The agent reexports the wire contracts from [solti-model](../solti-model).

```rust
use solti_agent::{Agent, Catalog, Request};
use solti_runtime::Context;
use std::time::Duration;

let mut catalog = Catalog::new();
catalog.command("count", 1, |_: Context, xs: Vec<u32>| async move {
    Ok::<_, ()>(xs.len())
})?.attempt_timeout(Duration::from_secs(2))?;
let agent = Agent::builder(catalog)
    .max_concurrent_attempts(8)
    .authorize(|req: &Request| req.id().starts_with("team-"))
    .build().await?;
let job = Request::run("team-7", "count", 1, [1, 2, 3])?;
let done = agent.dispatch_and_wait(job).await?;
agent.shutdown().await?;
```

## Admission and results

- `dispatch` returns a receipt. `status(id)` reads the current snapshot.
- `wait_for(id)` subscribes to an existing command or convergence pass.
  `dispatch_and_wait` binds that observer during admission, preserving its
  result across command eviction. A superseding revision returns `Stale`.
  Dropping the future detaches the observer. Cancel or remove explicitly.
- Commands run once per retained ID. At the limit an incoming command can
  evict the oldest completed command. Active commands retain their slots.
- Set `attempt_timeout` on a command or resource registration to limit each
  attempt of that version. Waiting for a permit takes no time from the limit.
  Without a limit, attempts can run indefinitely. A zero duration rejects
  the registration. Expiry drops the future and reports `Failure::Timeout`.
  With `solti::process::run(&ctx, &command)` or
  `solti::container::run(&ctx, &engine, "check")`, the agent waits for
  cleanup before reporting the result, starting another pass on that ID
  or finishing shutdown. This can extend the wait beyond the attempt
  timeout or stop grace. Other IDs can still run.
- Unconfirmed cleanup returns `AgentError::Cleanup` for the affected ID
  and at shutdown. The ID stays blocked in this agent. Check external
  state before restarting. Recovery can run the saved target again.
- Resource handlers compare and apply the desired state on each pass.
  Revisions replace older targets after cleanup. An identical revision is
  idempotent. `Remove` stops management and retains a revision watermark in
  the resource budget. Express destructive cleanup as an explicit target.
- `is_ready()` checks whether the local inbox is open and has capacity.
  Observe controller failure with `wait()`. Await `shutdown()` for the drain
  and final checkpoint. A stopped workload can return a successful result
  during cleanup. Inspect `stop_requested` alongside its phase. Pending passes
  cancelled by shutdown keep their desired revision for the next startup.
- A handler error produces `Failure::Application`. Use `ctx.emit()` for a safe
  diagnostic and configure `Agent::builder(catalog).output(...)` to receive it.
  The default sink discards records. The [tracing example](../solti/examples/agent_errors.rs)
  logs the message locally and prints the receipt separately.

## Trust and validation

An empty catalog denies execution. By default trusted callers may invoke every
registered capability and access retained data. Authenticate each connection.
Use `authorize` to enforce additional host rules, including status reads,
cancellation, duplicate deliveries and restored targets. Permission to issue a
request includes access to its response. The synchronous hook must be fast and
safe to call repeatedly. Authorization runs again after queueing and on each
periodic recheck. A denial during execution returns `Failure::Unauthorized`.
An unauthorized persisted target prevents startup.

Enable `schema` and derive `schemars::JsonSchema` on payload types to use
`command_with_schema` or `resource_with_schema`. The generated input schema
is advertised and compiled once. Validation runs before decoding. External
schema references cannot be fetched. Ordinary registrations use serde alone.
Schema defaults and examples can become public through capability discovery.

## Storage timeout

`Agent::builder(catalog).storage_timeout(duration)` limits each `Store::load`
and `Store::save` separately, including recovery and the final save. The default
is 30 seconds. The controller handles one call at a time. Slow storage
delays status queries and cancellation. The limit excludes synchronous
`open()`, queueing and handler cleanup. Total shutdown time can exceed it.

On timeout the agent reports `AgentError::Storage` with a `TimedOut` cause.
Startup fails or the running agent stops accepting work and drains without
retrying the write. The write may still commit. On restart, check the
recovered state before retrying work.

The timer needs the store future to yield to Tokio. Set I/O deadlines in
custom stores and keep blocking calls off runtime worker threads. See the
[local backend limits](../solti-storage/README.md#storage-timeouts).

## Recovery

State is volatile unless a [Store](src/store.rs) is configured. Protect stored
inputs and outputs. The agent records intent before running work. A failed save
closes admission. After a crash incomplete commands become
`Interrupted` and may already have affected external state. Supported
resources resume with the current catalog's timeouts.

A saved `Apply` without a matching resource handler keeps its input, revision
and resource slot. Other resources continue to run. Status reads, waits and
exact redeliveries return `AgentError::UnsupportedResource` with the ID,
operation, version and revision. Podium receives only `unsupported`.

For example, if `backup` v1 at revision 7 is missing, send a supported v2
`Apply` or a `Remove` at revision 8. Restarting with v1 registered also
resumes the original target if it is still current. Corrupt snapshots,
denied targets and invalid inputs for registered resources still fail startup.
