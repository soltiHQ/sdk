# solti-runner

Bind a reusable workload to a bounded queue. `Admission::Reject` refuses a busy
key. `Queue` waits in FIFO order. `Join(identity)` shares the oldest compatible
job on the same key, including its first input and cancellation authority.
Include all relevant parameters and access rights in that identity. A successful
join needs no extra capacity.

Keep the runner alive through `shutdown`. A dropped ticket detaches. A stopped
queued ticket returns `Error::Cancelled`. Once dispatched, check the typed
Tenure completion and stop reason. During `shutdown` the driver and supervisor
both request a stop. Tenure keeps the first accepted reason, which can be
`Requested` or `Shutdown` even without a call to `Job::cancel`. Later stop
requests can shorten the deadline without changing that reason.

## Limit attempts and retry work

By default each job runs once without a timeout. Set either option on the runner
before submitting jobs.

```rust
let runner = Runner::new(fetch, Config::default())?
    .with_attempt_timeout(Duration::from_secs(10))
    .with_retries(2);
```

This allows three attempts in total. Each attempt gets a fresh timeout after it
acquires a permit. A zero timeout allows one poll. The timer requires
cooperation from the handler. Expiry drops its future. External work can outlive
that future and overlap a retry.

Only enable retries for repeatable work. Tenure retries application errors,
timeouts and panics with its default backoff. A positive retry limit clones the
original input for each attempt, including the first. Single attempts accept
inputs without `Clone`, even with a timeout.

During backoff the job keeps its key and releases the attempt permit. Cancelling
it stops further retries and lets the next job take the key. Use
`Runner::subscribe()` to observe attempts and `Completion::attempts` for the
final count. For custom error filters and delays use `Runtime::task`.

## Share an attempt limit

`Runner::new` uses the runner's own `Config::max_concurrent_attempts`. To share
eight slots across independent runners, pass clones of one limit.

```rust
use solti::runner::{ConcurrencyLimit, Config, Runner};

let limit = ConcurrencyLimit::new(8)?;
let a = Runner::with_concurrency_limit(workload_a, Config::default(), limit.clone())?;
let b = Runner::with_concurrency_limit(workload_b, Config::default(), limit)?;
```

The shared limit replaces the local attempt limit. One runner can use all eight
slots. Each runner keeps its own queue bounds, keys, events and shutdown.
Stopping one runner leaves the others free to take its released slots. A parent
waiting for a child under the same exhausted limit can deadlock, even when they
run on different runners.

See the [shared limit tests](tests/shared_limit.rs).

For replacement, use `Runtime::task` directly. See the
[independent consumer](../../examples/consumer/src/main.rs) and
[queue tests](tests/queue.rs).
