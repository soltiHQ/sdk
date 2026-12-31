//! Attempt limits and retries through the public queue API.
use solti_runner::{Admission::Queue, Config, Phase, Runner};
use solti_runtime::{
    AttemptError, Context, StopReason, TaskError,
    observe::{Change, Phase as AttemptPhase},
};
use std::{cell::Cell, future::pending, time::Duration};
use tokio::{
    sync::mpsc,
    time::{Instant, timeout},
};

const LIMIT: Duration = Duration::from_secs(1);

fn is_backoff(change: &Change) -> bool {
    matches!(change, Change::Updated(s) if matches!(s.phase, AttemptPhase::Backoff { .. }))
}

#[tokio::test(start_paused = true)]
async fn one_shot_timeout_excludes_permit_and_queue_waits() {
    struct Input(Cell<u8>); // Send, neither Clone nor Sync.
    let (tx, mut starts) = mpsc::unbounded_channel();
    let worker = Runner::new(
        move |_: Context, input: Input| {
            tx.send(input.0.get()).unwrap();
            pending::<Result<(), ()>>()
        },
        Config {
            max_concurrent_attempts: 1,
            ..Config::default()
        },
    )
    .unwrap()
    .with_attempt_timeout(LIMIT);

    let submit = |key, id| {
        worker
            .submit(key, key, Input(Cell::new(id)), Queue)
            .unwrap()
    };
    let owner = submit("a", 1);
    assert_eq!(starts.recv().await, Some(1));
    let waiting = submit("b", 2);
    let queued = submit("b", 3);
    for job in [owner, waiting, queued] {
        let start = Instant::now();
        let done = timeout(LIMIT * 2, job.wait()).await.unwrap().unwrap();
        assert!(start.elapsed() >= LIMIT);
        assert!(matches!(
            done.result,
            Err(TaskError::Failed { error: AttemptError::Timeout { timeout, .. }, attempts: 1, .. })
                if timeout == LIMIT
        ));
    }
    assert_eq!(starts.try_recv(), Ok(2));
    assert_eq!(starts.try_recv(), Ok(3));
    worker.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn two_retries_produce_three_attempts_and_one_completion() {
    let worker = Runner::new(
        |_: Context, ()| pending::<Result<(), ()>>(),
        Config::default(),
    )
    .unwrap()
    .with_attempt_timeout(LIMIT)
    .with_retries(2);
    let (_, mut events) = worker.subscribe();
    let job = worker.submit("k", "timeout", (), Queue).unwrap();
    let done = timeout(LIMIT * 5, job.wait()).await.unwrap().unwrap();
    assert_eq!(done.attempts, 3);
    assert!(matches!(
        done.result,
        Err(TaskError::Failed {
            error: AttemptError::Timeout { .. },
            ..
        })
    ));
    worker.shutdown().await;

    let (mut starts, mut retries, mut finishes) = (0, 0, 0);
    while let Ok(event) = events.recv().await {
        for change in event.changes.iter() {
            match change {
                Change::Updated(s) if s.phase == AttemptPhase::Running => starts += 1,
                change if is_backoff(change) => retries += 1,
                Change::Finished { .. } => finishes += 1,
                _ => {}
            }
        }
    }
    assert_eq!((starts, retries, finishes), (3, 2, 1));
}

#[tokio::test(start_paused = true)]
async fn cancelling_during_backoff_passes_the_key_in_fifo_order() {
    let (tx, mut starts) = mpsc::unbounded_channel();
    let worker = Runner::new(
        move |_: Context, id: u8| {
            tx.send(id).unwrap();
            async move { if id == 0 { Err(()) } else { Ok(()) } }
        },
        Config::default(),
    )
    .unwrap()
    .with_retries(2);
    let (_, mut events) = worker.subscribe();
    let first = worker.submit("k", "retry", 0, Queue).unwrap();
    let second = worker.submit("k", "second", 1, Queue).unwrap();
    let third = worker.submit("k", "third", 2, Queue).unwrap();
    loop {
        let event = timeout(LIMIT, events.recv()).await.unwrap().unwrap();
        if event.changes.iter().any(is_backoff) {
            break;
        }
    }
    assert_eq!(worker.active()[1].phase, Phase::Queued);
    first.cancel();
    let done = timeout(LIMIT, first.wait()).await.unwrap().unwrap();
    assert_eq!(done.attempts, 1);
    assert!(matches!(
        done.result,
        Err(TaskError::Cancelled {
            reason: StopReason::Requested,
            ..
        })
    ));
    for job in [second, third] {
        assert!(job.wait().await.unwrap().result.is_ok());
    }
    for expected in [0, 1, 2] {
        assert_eq!(starts.try_recv(), Ok(expected));
    }
    assert!(worker.active().is_empty());
    worker.shutdown().await;
}
