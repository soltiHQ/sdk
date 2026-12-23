# solti-test

Use this crate as a development dependency when testing an SDK workload without a daemon. It exports `TestContext`, `Recorder` and `Captured` from `solti-runtime`. No direct Tenure dependency is required.

## Drive attempts with known replies

```rust
use solti_runtime::Workload;
use solti_test::{MockWorkload, TestContext};

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let mut test = TestContext::new("quota");
    let worker = MockWorkload::new([Err("expired"), Ok(9)]);
    let first = test.next_attempt();
    first.emit("checking");
    assert_eq!(worker.run(first, "local").await, Err("expired"));
    assert_eq!(worker.run(test.next_attempt(), "local").await, Ok(9));
    worker.assert_done();
    let calls = worker.take();
    assert_eq!(calls[1].attempt, 2);
    assert_eq!(calls[0].execution, calls[1].execution);
    assert_eq!(test.recorder().take()[0].bytes, b"checking");
}
```

Each mock clone shares one reply sequence and call history. An extra invocation panics and remains observable through `assert_done`, even after a supervisor catches the panic. The mock uses first-poll order. Concurrent calls can reach the mock in either order, so synchronize tests requiring a fixed caller sequence.

`test.cancel()` signals all contexts of that execution, including attempts created earlier. To check cooperative shutdown, wait until the operation is running, call `cancel`, then await its result.

## Replay process transcripts

Enable the `process` feature for `MockExecutor`, `Transcript` and `ProcessCall`. Supply a list of `Ok(Transcript::success("ready\n"))`, `Ok(Transcript::new(3, "", "failed"))` or `Err(solti_process::Error::Timeout)` outcomes. Use the same generic `Executor` bound in production and in tests.

A replay applies real command filters, redaction, line limits, capture limits and private stdin policy. It delivers stdout before stderr. Use real process tests to verify interleaving, OS signals and cleanup.

Use synthetic test data. Calls and output records remain in memory until taken or dropped. The process mock records arguments, environment key names and stdin length. Only the caller chooses whether arguments contain sensitive information.
