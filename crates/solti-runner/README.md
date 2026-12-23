# solti-runner

Bind a reusable workload to a bounded queue. `Admission::Reject` refuses a
busy key. `Queue` waits in FIFO order. `Join(identity)` shares the oldest
compatible job on the same key, including its first input and cancellation
authority. Include all relevant parameters and access rights in that identity.
A successful join needs no extra capacity.

Keep the runner alive through `shutdown`. A dropped ticket detaches. A stopped
queued ticket returns `Error::Cancelled`. Once dispatched, check the typed
Tenure completion and stop reason. During `shutdown` the driver and supervisor
both request a stop. Tenure keeps the first accepted reason, which can be
`Requested` or `Shutdown` even without a call to `Job::cancel`. Later stop
requests can shorten the deadline without changing that reason.

For replacement, use `Runtime::task` directly.
See the [independent consumer](../../examples/consumer/src/main.rs)
and [queue tests](tests/queue.rs).
