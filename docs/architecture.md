# SDK architecture and operating limits

## Dependency boundaries

`solti-runtime` adapts typed work to Tenure. `solti-observe` consumes its
events and records. These are the only unconditional SDK dependencies of
the facade. See the [crate and feature table](../README.md#choose-an-entry-point).

Use a plain `async fn(Context, I) -> Result<O, E>` or implement `Workload<I>`
for shared state. `Runtime::submit` moves its input into one attempt.
`Runtime::submit_with_timeout(key, work, input, limit)` adds a deadline to
that same path. Expiry yields `AttemptError::Timeout`. A zero limit permits
one poll. `Runtime::task` exposes Tenure's retry policy and requires a fresh
clone of the input for each attempt.
Use `Arc` for expensive repeatable inputs. A `Handle` preserves the final
typed result. Dropping it detaches. Keep the runtime alive through shutdown.

The [runtime](../crates/solti-runtime/src/lib.rs) delegates key ownership,
limits, policy and events to Tenure. Runtime defaults leave admission uncapped.
Use `Runtime::with_config` to bound keys and simultaneous attempts separately.
A waiting key still counts against the key limit. A timeout applies per attempt
after admission. A parent waiting on a child on the same supervisor can hold
the last permit. Call inline with the same context instead. The [probe
example](../crates/solti/examples/probe.rs) needs only one execution permit.

For trusted raw-line analysis, use `process::inspect(&ctx, &command, callback)`
or `process::inspect_with(&ctx, &local, &command, callback)` for a shared
process budget. Both observe cancellation and publish only sanitized lines
to the attempt sink and capture. Keep raw bytes out of logs and results.
The [external tests](../examples/consumer/src/main.rs) cover cancellation
from the inspector and redaction on both streams.

## Queued and inline work

Use Tenure's builder for replacement. `Runner` adds bounded FIFO admission
per key and opt-in joining. A join reuses the first input, output route,
name and cancellation authority. Choose a join identity covering every
property that must match, including the security context. Do not share a
ticket across callers who may not see the same result or cancel the job.
Waiting jobs hold no attempt permit. Capacities include active jobs.
`Running` means the head of a key, which may still await a Tenure permit.

`Runner::with_concurrency_limit` gives independent supervisors a
[shared attempt limit](../crates/solti-runner/README.md#share-an-attempt-limit).
This replaces the local attempt limit. Keys, queue bounds and shutdown
remain local. Nested submissions can deadlock across runners sharing the
last permit.

The application can feed jobs directly from a channel, CLI, message broker
or `Cron::tick`. It owns acknowledgement and missed-run policy. Each call to
[`tick()`](../crates/solti-cron/README.md) selects the first UTC occurrence
strictly after both the current time and the last tick returned by that
schedule. It skips missed occurrences and waits longer if the clock moves
back.

`workflow::then` shares the context and stops between steps on cancellation.
A retry reruns the whole composition. Cleanup and compensation remain
application decisions.

## Dispatch and replacement

The agent owns a private runtime. Remote requests reach it only through an application-selected transport. One controller serializes transitions,
records intent and admits attempts. A catalog entry binds an operation name,
positive version and invocation mode to a typed decoder and handler. Reject
untrusted fields in application inputs with `#[serde(deny_unknown_fields)]`.
Validate business constraints before touching external resources. An empty
catalog authorizes no operations. Avoid embedding arbitrary executable names,
flags, shell text or secrets in a remote schema.

| Action | First request | Redelivery and updates |
| --- | --- | --- |
| `Run` | Save intent, then launch one attempt | Same retained ID and payload return status. Different contents conflict |
| `Cancel` | Signal command and persist accepted stop | Read the terminal phase and `stop_requested` together |
| `Apply` | Launch a convergence pass | Equal requests are idempotent. Reject earlier revisions. Persist the newest goal before stopping a previous pass |
| `Remove` | Stop managing, retain a revision watermark | A higher revision can recreate the resource. External state remains untouched |
| `Status` | Return a receipt or a sanitized failure | A point-in-time query, independent of delivery acknowledgement |

An old pass may finish during replacement. The controller waits for its
completion and compares the active revision with durable intent before
publishing a result. Intermediate updates coalesce. A pass that sees a stop
can still return successfully.

The agent tracks the owners started via `solti::process` with the built-in
executor and `solti::container::run` with the attempt context. Each owner
keeps its own slot through [group cleanup](../crates/solti-process/README.md)
or [container removal](../crates/solti-container/README.md). Ending the
handler also signals owners started with a cloned context. The controller
can admit other IDs while waiting. Each attempt occupies one agent slot
until the last registered owner completes cleanup. The agent uses a separate
semaphore because Tenure can release its permit when the handler future ends,
while an adapter is still cleaning up. A queued handler starts its timer
only after acquiring the agent slot. A blocking handler can overrun a
cooperative timeout. Neither the timeout nor stop grace bounds cleanup.

For Docker, removal requires a verified container ID. An
[unconfirmed create](../crates/solti-container/README.md#failed-creation)
can leave an unstarted container on the daemon. The SDK never starts it.

If any owner cannot confirm cleanup, the agent returns `AgentError::Cleanup`
and holds that ID until shutdown. This block is local to the agent. Verify
external state before restarting. Direct calls to `Command` or `Engine`,
custom executors and unrelated application tasks manage their own cleanup.

The controller ticks every 30 seconds by default and rechecks idle resources,
including failed ones. A pass may run shortly before the next tick. The handler
must be safe to repeat. Avoid synchronized high-cost checks across large fleets.
By default the agent allows 32 simultaneous attempts, a 64-request inbox,
256 active or retained commands, and 256 resource identities including
tombstones. JSON input and result budgets default to 64 KiB each, at most
64 container levels. These limits cover encoded data. Workload allocations,
external process memory and filesystem effects require application limits.

When a command evicts the oldest completed entry, the controller removes
it from the history before saving the new intent. To keep large JSON drops
off the admission path, the new attempt can take ownership of the evicted
input and release it before waiting for an agent slot. That input can stay
in memory during the save and until the attempt starts or is dropped.
If the active count has reached `max_concurrent_attempts`, the controller
releases the input itself. This bounds the number of deferred inputs, while
the encoded payload limit does not bound their in-memory size.

## Recovery

The controller serializes [Store](../crates/solti-agent/src/store.rs) calls.
Each load and save has its own [cooperative timeout](../crates/solti-agent/README.md#storage-timeout)
of 30 seconds by default. The controller waits during each call. A timeout is
a storage failure and a pending write can still commit. A failed load rejects
startup. A failed save closes admission and triggers shutdown. The controller
saves the terminal command status before notifying waiters. For resources it
restores the goal and revision and checks the state again. An incomplete command
recovers as `Interrupted`. The application must determine whether an external
side effect occurred before retrying. The oldest completed command can be
evicted to admit a new one. Redelivery after eviction may execute again.
On restart, the agent checks authorization for every saved target. Only
resources supported by the current catalog enter reconciliation. An
[unsupported target](../crates/solti-agent/README.md#recovery) retains its
request and revision. Reads and redeliveries report `unsupported` until a
newer revision supersedes it or a later startup restores its handler.

The controller passes the full checkpoint and the IDs changed since the
previous commit to `Store::save_changes`. Its default implementation calls
`save`. Recovery and clean shutdown use `save` directly. The agent keeps
the full state in memory.

[FileStore](../crates/solti-storage) replaces the JSON snapshot with an atomic
rename and filesystem sync. `SqliteStore` commits the affected rows, command
eviction and the ordered list of completed IDs in one transaction. The first
save [upgrades v1 databases](../crates/solti-storage/README.md#sqlite-upgrades)
even during startup. Both backends use a dedicated directory, a single writer
and a 128 MiB limit on the equivalent JSON checkpoint. Both store cleartext.
Keep tokens outside snapshots. For larger stores or multiple hosts implement
`Store` with the required fencing, durability and deadlines. The SDK provides
no distributed coordination.

## Observation and delivery

Output sinks execute synchronously. Keep them fast, scrub payloads before
calling them and use bounded queues with an explicit overflow policy for
async delivery. `Output::tee` forwards the same record to two destinations.
[`observe::output`](../crates/solti-observe/README.md#live-output) moves
explicitly sanitized messages to a bounded channel.
Oversized records, a failed sanitizer, overflow and disconnect increment the
loss counter. Custom synchronous hooks run inside the attempt, so they must
avoid panics and blocking. Test recorders are unbounded and intended for
finite tests. `History::record` retains the most recent terminal changes
from one event cursor, independent of command receipt retention.

`metrics::observe` consumes a Tenure snapshot and subsequent revision batches.
A lagging observer resynchronizes active counts and reports a gap. Counters
cannot reconstruct missed completions. Applications may supply a closure,
a Prometheus collector, an OpenTelemetry meter or a pair of observers.
The optional `tracing` feature emits attempt spans without payloads. With
Podium enabled, it also reports exchange failures and recovery. The SDK
installs no global exporter, subscriber or HTTP listener by default.

A Podium session exchanges capability lists, requests and receipts. It keeps
one pending report in memory. `run_until` leaves shutdown with the caller.
`serve_until` retries HTTP exchange failures with backoff by default.
Until the server acknowledges or retires a pending report, new pulls wait,
including remote cancellation. On a stop signal the session drains a
standalone agent and tries a final flush. Registration is opt-in. Only an
explicitly attached output feed sends sanitized events. See the [protocol
proposal](../crates/solti-podium/README.md) for sequencing and failure handling.
