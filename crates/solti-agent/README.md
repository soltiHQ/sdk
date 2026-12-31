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

`Catalog::command` takes an input type that implements
`DeserializeOwned + Send + 'static`. The agent moves the decoded value into
the handler once. The input needs neither `Clone` nor `Sync`.
`command_with_schema` also requires `JsonSchema`. Resource inputs still
require `Clone + Sync` because the agent keeps the desired value and clones
it for each pass. All handlers must be `Send + Sync`.

The original JSON request stays in the command history for deduplication.
With an authorization policy, the agent also keeps a copy of the request
to check permissions again before execution.

- `dispatch` returns a receipt. `status(id)` reads the retained status without
  waiting for completion. A new revision or restored resource starts in
  `Running` without a result. During a periodic recheck of the same revision,
  `status` keeps the last `Ready` with its output or `Failed` with its failure.
  A stalled check can leave that result visible indefinitely.
- `wait_for(id)` waits for the command or resource pass active when the
  controller handles the request, including queueing and managed cleanup.
  Even when `status.is_settled()` is true, a recheck can be in progress.
  Between passes, `wait_for` returns the retained status immediately.
- `dispatch_and_wait` attaches the observer during admission, preserving its
  result across command eviction. Repeating the same `Apply` waits for any
  current pass. A superseding revision returns `Stale` to existing waiters.
  Dropping the future detaches the observer. Cancel or remove explicitly.
- A command can be cancelled before it starts. Its handler runs at most
  once per retained ID. At the command limit a new ID can evict the oldest
  completed command. Active commands retain their records.
- Set `attempt_timeout` on a command or resource registration to limit each
  attempt of that version. Waiting for a permit takes no time from the limit.
  Without a limit, attempts can run indefinitely. A zero duration rejects
  the registration. Expiry drops the future and reports `Failure::Timeout`.
  The timer is cooperative. A blocking handler can overrun the limit.
  With `solti::process::run(&ctx, &command)` or
  `solti::container::run(&ctx, &engine, "check")`, the agent waits for
  cleanup before reporting the result, starting another pass on that ID
  or finishing shutdown. This can extend the wait beyond the attempt
  timeout or stop grace. An attempt holds one agent slot through all its
  registered cleanup. Other IDs can start if another slot is available.
  One handler may start several children. Use `process::Local` or a shared
  `container::Engine` for a separate limit on external owners.
- Unconfirmed cleanup returns `AgentError::Cleanup` for the affected ID
  and at shutdown. The ID stays blocked in this agent. Check external
  state before restarting. Recovery can run the saved target again.
- Resource handlers compare and apply the desired state on each pass.
  Revisions replace older targets after cleanup. An identical revision is
  idempotent. `Remove` stops management and retains a revision watermark in
  the resource budget. Express destructive cleanup as an explicit target.
  Equality compares the original parsed JSON before application defaults.
  Reusing a revision for `{}` and `{"renew_days":30}` conflicts even if the
  handler would decode them identically. Resend the original request or
  increase the revision when changing it.
- `is_ready()` checks whether the local inbox is open and has capacity.
  `is_saturated()` checks whether all agent attempt slots are occupied,
  including managed cleanup. Queued work does not count.
  Both methods can return true. The agent can still accept work, status
  queries and cancellations while all attempts are busy.
  `snapshot()` and `subscribe()` describe runtime submissions. A running
  submission may wait for a cleanup slot and cleanup can outlive a submission.
  An operation timeout is a failed task in Tenure and `Failure::Timeout` in
  agent status.
- Observe controller failure with `wait()`. Await `shutdown()` for the drain
  and final checkpoint. A stopped workload can return a successful result
  during cleanup. Inspect `stop_requested` alongside its phase. Pending passes
  cancelled by shutdown keep their desired revision for the next startup.

## Local diagnostics

`AgentError::code()` remains the machine-readable rejection code. Match
`AgentError::InvalidConfig(reason)` for a limit or timer diagnostic and
`AgentError::InvalidInput(error)` for an operation input error. These
variants now carry data. Use `(_)` in matches that only check the category.

For invalid input, `Display` and `Debug` include the registered operation and
version. A local caller of `dispatch` or `dispatch_and_wait` can inspect
`error.detail()` while it holds the error. Serde messages may omit the
field path. Schema validation includes the JSON path to the failing value.

Treat `detail()` as sensitive. It can contain input values or user-supplied
keys. Keep it out of logs. The SDK omits it from the error source chain and
tracing events. A Podium session sends `invalid_input` and discards the
detail. It cannot be retrieved through `status()`. A decoder panic produces
a fixed diagnostic. Application panic hooks run independently.

## Errors and cancellation

By default an error becomes `Failure::Application`. To publish a stable reason,
return `HandlerError::Code("disk_full")`. Only the explicit code enters
`Status.application_code` and the checkpoint. A code must contain 1–64
lowercase ASCII letters, digits or underscores. An invalid code is omitted.
Use public constants only. Arbitrary error text stays local. See the
[tracing example](../solti/examples/agent_errors.rs) for an independent,
sanitized diagnostic via `ctx.emit()`. The default sink discards messages.

A requested stop can still end in success or failure. An explicit
`HandlerError::Cancelled` after a stop gives `Phase::Cancelled`. Without a
stop it is an application failure. The facade recognizes the corresponding
`process::Error::Cancelled` and `container::Error::Cancelled` when those
features are enabled. Direct `solti-agent` users enable its matching feature.
Return the exact type or `Box<dyn Error + Send + Sync>`. Map custom wrappers
explicitly. The agent never searches error strings or source chains.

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

`Agent::builder(catalog).storage_timeout(duration)` limits each call to
`Store::load`, `Store::save` or `Store::save_changes` separately, including
recovery and the final save. The default is 30 seconds.
The controller handles one call at a time. Slow storage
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
inputs and outputs. The agent saves intent before launching work and saves
a command's terminal status before returning it to waiters. A failed save
closes admission. After a crash incomplete commands become `Interrupted`
and may already have affected external state.

Restoring a saved checkpoint calls `Store::save` during startup. This can
[upgrade an existing SQLite database](../solti-storage/README.md#sqlite-upgrades)
before the agent accepts work.

Call `commands()` after startup, before accepting new commands that might evict
recovered entries. It lists retained commands in ID order, including active
ones. Each entry requires permission to read that ID's status. The list excludes
resources, inputs and outputs. It uses the same bounded inbox as `status(id)`
and does not read the store again.

```rust
for command in agent.commands().await? {
    if command.cleanup_failed || command.phase == Phase::Interrupted {
        verify_external_state(&command.id).await?;
    }
}
```

The list shows the last recorded phase and does not pin entries. Check
`cleanup_failed` before interpreting `Running` or `Stopping`. When cleanup
cannot be confirmed, the flag is true and `status(id)` returns
`AgentError::Cleanup`. The ID stays blocked for this agent's lifetime. Pending
cleanup alone does not set the flag. After a restart the flag is false and an
unfinished command is `Interrupted`. Verify external state in either case before
retrying.

For resources the agent restores the desired request and revision. It clears
the previous observation and checks supported targets again with the current
catalog's timeouts, even after a clean shutdown.

Killing the agent with `SIGKILL` can leave a child or container running.
When that matters, isolate the workload under a supervisor that owns its
lifetime. Verify the external state before retrying interrupted commands.
Use an application idempotency key for effects that must survive eviction.

A saved `Apply` without a matching resource handler keeps its input, revision
and resource slot. Other resources continue to run. Status reads, waits and
exact redeliveries return `AgentError::UnsupportedResource` with the ID,
operation, version and revision. Podium receives only `unsupported`.

For example, if `backup` v1 at revision 7 is missing, send a supported v2
`Apply` or a `Remove` at revision 8. Restarting with v1 registered also
resumes the original target if it is still current. Corrupt snapshots,
denied targets and invalid inputs for registered resources still fail startup.
