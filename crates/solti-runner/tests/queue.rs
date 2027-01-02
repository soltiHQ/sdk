//! Admission and cancellation from outside the crate.
use solti_runner::{
    Admission::{Join, Queue, Reject},
    Config, Error, Phase, Runner,
};
use solti_runtime::{Context, StopReason, TaskError};
use std::{sync::Arc, time::Duration};
use tokio::sync::{mpsc, oneshot};

#[tokio::test]
async fn fifo_cancellation_and_independent_keys() {
    let (tx, mut entered) = mpsc::unbounded_channel();
    let worker = Runner::new(
        move |_: Context, id: u8| {
            let tx = tx.clone();
            async move {
                let (release, gate) = oneshot::channel();
                tx.send((id, release)).unwrap();
                gate.await
            }
        },
        Config {
            capacity: 4,
            per_key: 3,
            ..Default::default()
        },
    )
    .unwrap();
    let first = worker.submit("a", "A", 1, Reject).unwrap();
    let (id, go) = entered.recv().await.unwrap();
    assert_eq!(id, 1);
    assert_eq!(worker.submit("a", "B", 2, Reject).unwrap_err(), Error::Busy);
    let second = worker.submit("a", "A", 2, Queue).unwrap();
    let third = worker.submit("a", "C", 3, Queue).unwrap();
    assert_eq!(worker.submit("a", "D", 4, Queue).unwrap_err(), Error::Full);
    let other = worker.submit("b", "B", 4, Queue).unwrap();
    assert_eq!(worker.submit("c", "C", 5, Queue).unwrap_err(), Error::Full);
    assert_eq!(worker.active()[1].phase, Phase::Queued);
    second.cancel();
    assert_eq!(second.wait().await.unwrap_err(), Error::Cancelled);
    let (id, done) = entered.recv().await.unwrap();
    assert_eq!(id, 4);
    done.send(()).unwrap();
    assert!(other.wait().await.unwrap().result.is_ok());
    let fourth = worker.submit("a", "D", 5, Queue).unwrap();
    go.send(()).unwrap();
    for expected in [3, 5] {
        let (id, done) = entered.recv().await.unwrap();
        assert_eq!(id, expected);
        done.send(()).unwrap();
    }
    for job in [first, third, fourth] {
        assert!(job.wait().await.unwrap().result.is_ok());
    }
    assert!(worker.active().is_empty());
    worker.shutdown().await;
    assert_eq!(
        worker.submit("a", "X", 1, Queue).unwrap_err(),
        Error::Closed
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_join_shares_exactly_one_non_clone_result_at_capacity() {
    struct Answer(u64);
    let worker = Arc::new(
        Runner::new(
            |_: Context, value: oneshot::Receiver<u64>| async { value.await.map(Answer) },
            Config {
                capacity: 1,
                per_key: 1,
                ..Default::default()
            },
        )
        .unwrap(),
    );
    let (tx, rx) = oneshot::channel();
    let first = worker
        .submit("k", "original", rx, Join("v1".into()))
        .unwrap();
    let mut tickets = Vec::new();
    for _ in 0..64 {
        let worker = worker.clone();
        tickets.push(tokio::spawn(async move {
            worker
                .submit("k", "joined", oneshot::channel().1, Join("v1".into()))
                .unwrap()
        }));
    }
    let mut waiting = Vec::new();
    for t in tickets {
        waiting.push(t.await.unwrap());
    }
    assert!(matches!(
        worker.submit("k", "changed", oneshot::channel().1, Join("v2".into())),
        Err(Error::Full)
    ));
    tx.send(42).unwrap();
    let done = first.wait().await.unwrap();
    assert_eq!(done.result.as_ref().unwrap().0, 42);
    for job in waiting {
        assert_eq!(job.name(), "original");
        assert!(Arc::ptr_eq(&done, &job.wait().await.unwrap()));
    }
    worker.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn shutdown_drains_an_uncooperative_attempt_and_discards_waiters() {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let worker = Runner::new(
        move |_: Context, (): ()| {
            tx.send(()).unwrap();
            std::future::pending::<Result<(), ()>>()
        },
        Config {
            grace: Duration::from_millis(1),
            ..Default::default()
        },
    )
    .unwrap();
    let running = worker.submit("one", "current", (), Queue).unwrap();
    let queued = worker.submit("one", "waiting", (), Queue).unwrap();
    rx.recv().await.unwrap();
    tokio::join!(worker.shutdown(), worker.shutdown());
    assert!(running.is_finished() && queued.is_finished());
    let done = running.wait().await.unwrap();
    assert_eq!(done.attempts, 1);
    assert!(matches!(
        done.stop_reason,
        Some(StopReason::Requested | StopReason::Shutdown)
    ));
    assert!(matches!(
        done.result,
        Err(TaskError::Cancelled { reason, .. }) if Some(reason) == done.stop_reason
    ));
    assert_eq!(queued.wait().await.unwrap_err(), Error::Cancelled);
    assert!(rx.try_recv().is_err());
    assert!(worker.active().is_empty());
}

#[tokio::test]
async fn panic_releases_the_key() {
    let worker = Runner::new(
        |_: Context, fail: bool| async move {
            assert!(!fail);
            Ok::<_, ()>(())
        },
        Config::default(),
    )
    .unwrap();
    let bad = worker.submit("one", "panic", true, Queue).unwrap();
    let next = worker.submit("one", "ok", false, Queue).unwrap();
    assert!(bad.wait().await.unwrap().result.is_err());
    assert!(next.wait().await.unwrap().result.is_ok());
    worker.shutdown().await;
}

#[tokio::test]
async fn faulty_waiter_cannot_interrupt_join_handoff_or_shutdown() {
    use std::task::{Context as PollContext, Wake, Waker};
    struct Broken;
    impl Wake for Broken {
        fn wake(self: Arc<Self>) {
            panic!("broken waiter")
        }
    }
    let worker = Runner::new(
        |_: Context, (): ()| async { Ok::<_, ()>(()) },
        Config::default(),
    )
    .unwrap();
    let first = worker.submit("one", "first", (), Queue).unwrap();
    let next = worker.submit("one", "next", (), Queue).unwrap();
    let mut bad = std::pin::pin!(first.wait());
    let waker = Waker::from(Arc::new(Broken));
    assert!(
        bad.as_mut()
            .poll(&mut PollContext::from_waker(&waker))
            .is_pending()
    );
    tokio::time::timeout(Duration::from_secs(2), async {
        assert!(first.wait().await.unwrap().result.is_ok());
        assert!(next.wait().await.unwrap().result.is_ok());
        worker.shutdown().await;
    })
    .await
    .unwrap();
}
