//! Inline composition under a single permit.
use solti_runtime::{Config, Context, Runtime, Workload, test_util::TestContext};
use solti_workflow::{Error, then};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Notify;

#[tokio::test]
async fn one_attempt_shares_context_and_preserves_errors() {
    let runtime = Runtime::with_config(Config::default().with_max_concurrent_attempts(1)).unwrap();
    let pair = then(
        |ctx: Context, (): ()| async move { Ok::<_, u8>(ctx.id()) },
        |ctx: Context, id| async move {
            assert_eq!(id, ctx.id());
            Ok::<_, &'static str>(42)
        },
    );
    assert_eq!(
        runtime
            .submit("once", pair, ())
            .unwrap()
            .await
            .result
            .unwrap(),
        42
    );
    runtime.shutdown(Duration::ZERO).await;
    let mut test = TestContext::new("failure");
    let sequence = then(
        |_: Context, value: Result<u8, u8>| async move { value },
        |_: Context, _: u8| async { Err::<(), _>("second") },
    );
    assert_eq!(
        sequence.run(test.next_attempt(), Err(1)).await,
        Err(Error::First(1))
    );
    assert_eq!(
        sequence.run(test.next_attempt(), Ok(2)).await,
        Err(Error::Second("second"))
    );
}

#[tokio::test]
async fn stop_between_steps_prevents_the_next_side_effect() {
    let mut test = TestContext::new("cancel");
    let ready = Arc::new(Notify::new());
    let started = ready.clone();
    let pair = then(
        move |ctx: Context, (): ()| {
            let started = started.clone();
            async move {
                started.notify_one();
                ctx.cancelled().await;
                Ok::<_, ()>(())
            }
        },
        |_: Context, (): ()| async { Ok::<_, ()>(()) },
    );
    let (result, ()) = tokio::join!(pair.run(test.next_attempt(), ()), async {
        ready.notified().await;
        test.cancel();
    });
    assert_eq!(result, Err(Error::Cancelled));
}
