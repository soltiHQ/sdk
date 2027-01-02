# solti-runtime

Local typed workloads built on Tenure. Reuse an async function, or implement
`Workload<I>` on a service that owns its dependencies.

- `runtime.submit(key, work, input)` moves the input into one attempt.
- `runtime.submit_with_timeout(key, work, input, limit)` also accepts a
  move-only input. Expiry yields `AttemptError::Timeout`. See the
  [documents example](../../examples/consumer/documents/src/main.rs).
- `runtime.task(work, input)` takes a cloneable input and exposes the Tenure
  builder for retry policy, backoff, stable-run retry reset (`reset_after`),
  timeout and atomic replacement (`replace` or `replace_current`).
- `runtime.supervisor().lookup(&key)` reads the owner and optional reservation
  without copying the whole registry.

`Context` adds revision-aware
output and progress to the attempt signal. The process-local execution ID
is stable across retries and changes on the next submission.

See [typed retry](../solti/examples/local.rs) and the [public tests](tests/local.rs).
Enable `test-util` for standalone cancellable contexts and a recorder.
Enable `tracing` to instrument attempts with the application's subscriber.

## Inline workflows

Enable `workflow` and import `solti_runtime::workflow::{then, Error}`.
This module replaces the standalone `solti-workflow` crate. The facade keeps
the `solti::workflow` path.

[`then(first, second)`](src/workflow.rs) passes the first step's output to
the second. Both run in one attempt and share its context. An error in
the first step or cancellation observed between steps skips the second.
A retry starts again at the first step. Make that step safe to repeat.
See the [composition tests](src/workflow/tests.rs).
