# solti-agent

Register typed operations in a local catalog and run them with Tenure on Tokio.
The agent reexports the wire contracts from [solti-model](../solti-model).

```rust
use solti_agent::{Agent, Catalog, Request};
use solti_runtime::Context;

let mut catalog = Catalog::new();
catalog.command("count", 1, |_: Context, xs: Vec<u32>| async move {
    Ok::<_, ()>(xs.len())
})?;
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
- Resource handlers compare and apply the desired state on each pass.
  Revisions replace older targets after cleanup. An identical revision is
  idempotent. `Remove` stops management and retains a revision watermark in
  the resource budget. Express destructive cleanup as an explicit target.
- `is_ready()` checks whether the local inbox is open and has capacity.
  Observe controller failure with `wait()`. Await `shutdown()` for the drain
  and final checkpoint. A stopped workload can return a successful result
  during cleanup. Inspect `stop_requested` alongside its phase. Desired targets
  not launched before shutdown are saved as `Cancelled`, not `Running`; their
  revisions remain available for reconciliation on restart.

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

## Recovery

State is volatile unless a [Store](src/store.rs) is configured. Saves serialize
through one controller. Slow storage delays requests and cancellation. A failed
save closes admission. Protect stored inputs and outputs. The agent records
intent before running work. After a crash incomplete commands become
`Interrupted` and may already have affected external state. Restored desired
resources converge again. See the [working example](../solti/examples/agent.rs).
