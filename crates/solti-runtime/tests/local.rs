//! Public runtime behavior, including a non-serializable workload.

use solti_runtime::{
    AttemptError, CancelResult, Config, Context, Runtime, StopReason, SubmitError, TaskError,
    Workload,
    policy::{Backoff, Restart},
};
use std::{sync::Arc, time::Duration};
use tokio::sync::Notify;

#[derive(Debug, PartialEq)]
enum Fault {
    Offline,
    Denied,
}

struct Scan;

impl Workload<Arc<u32>> for Scan {
    type Output = u32;
    type Error = Fault;

    async fn run(&self, ctx: Context, input: Arc<u32>) -> Result<u32, Fault> {
        match *input {
            0 => Err(Fault::Denied),
            _ if ctx.attempt() == 1 => Err(Fault::Offline),
            value => Ok(value),
        }
    }
}

#[tokio::test(start_paused = true)]
async fn errors_are_typed_and_retries_are_opt_in() {
    let runtime = Runtime::new().unwrap();
    let job = runtime.submit("key", Scan, Arc::new(10)).unwrap().await;
    assert!(matches!(
        job.result,
        Err(TaskError::Failed {
            error: AttemptError::Task {
                error: Fault::Offline,
                ..
            },
            attempts: 1,
            ..
        })
    ));
    for input in [0, 1] {
        let done = runtime
            .task(Scan, Arc::new(input))
            .policy(
                Restart::on_failure()
                    .max_retries(3)
                    .retry_if(|e: &Fault| *e == Fault::Offline),
            )
            .backoff(Backoff::constant(Duration::from_secs(2)))
            .submit("key")
            .unwrap()
            .await;
        assert_eq!(done.attempts, input + 1);
        if input > 0 {
            assert_eq!(done.result.unwrap(), input);
        } else {
            assert!(matches!(
                done.result,
                Err(TaskError::Failed {
                    error: AttemptError::Task {
                        error: Fault::Denied,
                        ..
                    },
                    ..
                })
            ));
        }
    }
    runtime.shutdown(Duration::ZERO).await;
}

#[tokio::test]
async fn admission_replacement_and_shutdown_share_one_supervisor() {
    let rt = Runtime::with_config(
        Config::default()
            .with_max_keys(1)
            .with_max_concurrent_attempts(1),
    )
    .unwrap();
    let started = Arc::new(Notify::new());
    let old = rt
        .submit(
            "a",
            |ctx: Context, ready: Arc<Notify>| async move {
                ready.notify_one();
                ctx.cancelled().await;
                Ok::<_, ()>(42)
            },
            started.clone(),
        )
        .unwrap();
    started.notified().await;
    assert_eq!(
        rt.submit("a", Scan, Arc::new(1)).unwrap_err(),
        SubmitError::KeyBusy
    );
    assert_eq!(
        rt.submit("b", Scan, Arc::new(1)).unwrap_err(),
        SubmitError::KeyLimit
    );
    let before = rt.supervisor().lookup(old.key()).unwrap();
    assert_eq!(before.owner.id, old.id());
    assert!(before.reservation.is_none());
    let new = rt
        .task(|_: Context, (): ()| async { Ok::<_, ()>("ok") }, ())
        .replace_current(old.key(), Duration::from_secs(1))
        .unwrap();
    let done = old.await;
    assert_eq!(done.stop_reason, Some(solti_runtime::StopReason::Replaced));
    assert_eq!(done.result.unwrap(), 42);
    assert_eq!(new.await.result.unwrap(), "ok");
    rt.shutdown(Duration::ZERO).await;
    assert_eq!(
        rt.submit("a", Scan, Arc::new(1)).unwrap_err(),
        SubmitError::Closed
    );
}

#[tokio::test(start_paused = true)]
async fn timeout_does_not_require_cooperative_stop() {
    let rt = Runtime::new().unwrap();
    let done = rt
        .task(
            |ctx: Context, (): ()| async move {
                ctx.cancelled().await;
                Ok::<_, ()>(())
            },
            (),
        )
        .timeout(Duration::from_secs(1))
        .submit("timeout")
        .unwrap()
        .await;
    assert!(matches!(
        done.result,
        Err(TaskError::Failed {
            error: AttemptError::Timeout { .. },
            ..
        })
    ));
    rt.shutdown(Duration::ZERO).await;
}

#[cfg(feature = "test-util")]
#[tokio::test]
async fn tee_preserves_streams_without_mixing_routes() {
    use solti_runtime::{Output, Stream, test_util::Recorder};
    let a = Recorder::default();
    let b = Recorder::default();
    let rt = Runtime::new().unwrap();
    let local = rt
        .clone()
        .with_output(Output::new(a.clone()).tee(b.clone()));
    for runtime in [&rt, &local] {
        runtime
            .submit(
                "probe",
                |ctx: Context, (): ()| async move {
                    ctx.with_revision(3).write(Stream::Stderr, b"raw\xff");
                    Ok::<_, ()>(())
                },
                (),
            )
            .unwrap()
            .await
            .result
            .unwrap();
    }
    let seen = a.take();
    assert_eq!(seen, b.take());
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].bytes, b"raw\xff");
    assert_eq!(seen[0].revision, Some(3));
    assert_eq!(seen[0].stream, Stream::Stderr);
    rt.shutdown(Duration::ZERO).await;
}

#[cfg(feature = "test-util")]
#[tokio::test]
async fn execution_id_spans_retries_and_changes_on_key_reuse() {
    let recorder = solti_runtime::test_util::Recorder::default();
    let runtime = Runtime::new().unwrap().with_output(recorder.clone());
    for _ in 0..2 {
        runtime
            .task(
                |ctx: Context, (): ()| async move {
                    ctx.progress(ctx.attempt().into(), Some(2));
                    if ctx.attempt() == 1 { Err(()) } else { Ok(()) }
                },
                (),
            )
            .policy(Restart::on_failure().max_retries(1))
            .submit("same")
            .unwrap()
            .await
            .result
            .unwrap();
    }
    let records = recorder.take();
    assert_eq!(records.len(), 4);
    assert_eq!(records[0].execution, records[1].execution);
    assert_ne!(records[1].execution, records[2].execution);
    assert_eq!(records[1].progress.unwrap().completed, 2);
    runtime.shutdown(Duration::ZERO).await;
}

#[tokio::test(start_paused = true)]
async fn shutdown_shortens_an_existing_stop_and_preserves_its_reason() {
    let rt = Runtime::new().unwrap();
    let ready = Arc::new(Notify::new());
    let stopping = Arc::new(Notify::new());
    let job = rt
        .submit(
            "disk",
            |ctx: Context, (ready, stopping): (Arc<Notify>, Arc<Notify>)| async move {
                ready.notify_one();
                ctx.cancelled().await;
                stopping.notify_one();
                std::future::pending::<Result<(), ()>>().await
            },
            (ready.clone(), stopping.clone()),
        )
        .unwrap();
    ready.notified().await;
    assert_eq!(job.cancel(Duration::MAX), CancelResult::Accepted);
    stopping.notified().await;
    let now = tokio::time::Instant::now();
    tokio::time::timeout(Duration::from_secs(3), rt.shutdown(Duration::from_secs(2)))
        .await
        .unwrap();
    assert_eq!(now.elapsed(), Duration::from_secs(2));
    assert_eq!(job.await.stop_reason, Some(StopReason::Requested));
}

#[tokio::test]
async fn a_submission_id_from_another_runtime_cannot_target_a_matching_key() {
    let one = Runtime::new().unwrap();
    let two = Runtime::new().unwrap();
    let work = |ctx: Context, (): ()| async move {
        ctx.cancelled().await;
        Ok::<_, ()>(())
    };
    let a = one.submit("same", work, ()).unwrap();
    let b = two.submit("same", work, ()).unwrap();
    assert_ne!(a.id(), b.id());
    assert_eq!(
        two.supervisor().cancel(b.key(), a.id(), Duration::ZERO),
        CancelResult::Finished
    );
    assert_eq!(
        two.task(work, ())
            .replace(b.key(), a.id(), Duration::ZERO)
            .unwrap_err(),
        SubmitError::StaleTarget
    );
    assert_eq!(two.supervisor().lookup(b.key()).unwrap().owner.id, b.id());
    assert_eq!(
        two.supervisor().lookup(b.key()).unwrap().owner.stop_reason,
        None
    );
    one.shutdown(Duration::ZERO).await;
    two.shutdown(Duration::ZERO).await;
}

#[tokio::test(start_paused = true)]
async fn retry_reset_updates_the_budget_and_backoff_only_when_opted_in() {
    let runtime = Runtime::new().unwrap();
    let workload = |ctx: Context, (): ()| async move {
        match ctx.attempt() {
            2 => tokio::time::sleep(Duration::from_secs(10)).await,
            4 => return Ok::<_, ()>(4),
            _ => {}
        }
        Err(())
    };
    for reset in [false, true] {
        let now = tokio::time::Instant::now();
        let task = runtime
            .task(workload, ())
            .policy(Restart::on_failure().max_retries(2))
            .backoff(Backoff::exponential(Duration::from_secs(1), Duration::from_secs(8)).unwrap());
        let task = if reset {
            task.reset_after(Duration::from_secs(10))
        } else {
            task
        };
        let done = task.submit("retry").unwrap().await;
        if reset {
            assert_eq!(done.result.unwrap(), 4);
            assert_eq!(now.elapsed(), Duration::from_secs(14));
        } else {
            assert_eq!(done.attempts, 3);
            assert!(done.result.is_err());
            assert_eq!(now.elapsed(), Duration::from_secs(13));
        }
    }
    runtime.shutdown(Duration::ZERO).await;
}
