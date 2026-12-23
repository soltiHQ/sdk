//! Typed, independently driven workload attempts.

use solti_runtime::{AttemptError, Context, Runtime, TaskError, Workload};
use solti_test::{MockWorkload, TestContext};

struct Owned(&'static str);

#[tokio::test]
async fn shared_workload_keeps_move_only_inputs_and_typed_outcomes() {
    let mut test = TestContext::new("sensitive-key");
    let mock = MockWorkload::new([Err(Owned("secret failure")), Ok(Owned("secret success"))]);
    let clone = mock.clone();
    let error = mock
        .run(test.next_attempt().with_revision(9), Owned("secret input"))
        .await;
    assert!(matches!(error, Err(Owned("secret failure"))));
    assert_eq!(clone.remaining(), 1);
    test.cancel();
    let result = clone.run(test.next_attempt(), Owned("different")).await;
    assert!(matches!(result, Ok(Owned("secret success"))));
    clone.assert_done();

    let calls = mock.take();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].input.0, "secret input");
    assert_eq!(calls[0].revision, Some(9));
    assert_eq!(calls[0].execution, calls[1].execution);
    assert_eq!(calls[0].key.as_str(), "sensitive-key");
    assert_eq!(calls[1].attempt, 2);
    assert!(!calls[0].cancelled);
    assert!(calls[1].cancelled);
    assert!(clone.take().is_empty());
    let debug = format!("{calls:?} {mock:?}");
    assert!(!debug.contains("secret"));
    assert!(!debug.contains("sensitive-key"));
}

#[tokio::test]
async fn unpolled_attempt_does_not_consume_an_outcome() {
    let mock = MockWorkload::new([Ok::<_, ()>(9)]);
    let mut test = TestContext::new("key");
    drop(mock.run(test.next_attempt(), "unused"));
    assert!(mock.take().is_empty());
    assert_eq!(mock.remaining(), 1);
    assert_eq!(mock.run(test.next_attempt(), "used").await, Ok(9));
    mock.assert_done();
    assert_eq!(mock.take()[0].input, "used");
}

#[tokio::test]
async fn unexpected_calls_stay_visible_after_supervisor_contains_a_panic() {
    let runtime = Runtime::new().unwrap();
    let mock = MockWorkload::<(), (), ()>::new([]);
    let done = runtime.submit("extra", mock.clone(), ()).unwrap().await;
    assert!(matches!(
        done.result,
        Err(TaskError::Failed {
            error: AttemptError::Panicked { .. },
            ..
        })
    ));
    assert_eq!(mock.take().len(), 1);
    assert!(std::panic::catch_unwind(|| mock.assert_done()).is_err());
    runtime.shutdown(std::time::Duration::ZERO).await;
}

#[tokio::test]
async fn cancellation_after_work_started_reaches_real_handler() {
    async fn worker(ctx: Context) {
        ctx.progress(1, Some(2));
        ctx.cancelled().await;
        ctx.emit("released");
    }
    let mut test = TestContext::new("key");
    let task = worker(test.next_attempt());
    let stop = async {
        assert_eq!(test.recorder().take()[0].progress.unwrap().completed, 1);
        test.cancel();
    };
    tokio::join!(biased; task, stop);
    assert_eq!(test.recorder().take()[0].bytes, b"released");
}
