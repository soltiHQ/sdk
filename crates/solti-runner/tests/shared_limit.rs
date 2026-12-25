//! Sharing attempt permits must leave keys, queues and shutdown independent.
use solti_runner::{Admission::Queue, ConcurrencyLimit, Config, Error, Runner};
use solti_runtime::{Context, TaskError, observe::Phase};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use tokio::time::timeout;

type Worker = Runner<(), (), ()>;
type Starts = mpsc::UnboundedReceiver<oneshot::Sender<()>>;

fn worker(limit: &ConcurrencyLimit) -> (Worker, Starts) {
    let (started, starts) = mpsc::unbounded_channel();
    let runner = Runner::with_concurrency_limit(
        move |_: Context, ()| {
            let (release, gate) = oneshot::channel();
            started.send(release).unwrap();
            async move { gate.await.map_err(|_| ()) }
        },
        Config {
            max_concurrent_attempts: 1,
            grace: Duration::ZERO,
            ..Config::default()
        },
        limit.clone(),
    )
    .unwrap();
    (runner, starts)
}

async fn waiting(runner: &Worker, starts: &mut Starts, key: &str) {
    // With paused time the clock advances automatically once runnable work drains.
    assert!(
        timeout(Duration::from_secs(1), starts.recv())
            .await
            .is_err()
    );
    let (snapshot, _) = runner.subscribe();
    assert!(
        snapshot
            .submissions
            .iter()
            .any(|s| s.key.as_str() == key && s.phase == Phase::Ready && s.attempts == 0)
    );
}

#[tokio::test(start_paused = true)]
async fn shutdown_of_a_waiter_does_not_need_the_owners_permit() {
    timeout(Duration::from_secs(10), async {
        let limit = ConcurrencyLimit::new(1).unwrap();
        let (a, mut starts_a) = worker(&limit);
        let (b, mut starts_b) = worker(&limit);
        let owner = a.submit("k", "owner", (), Queue).unwrap();
        let release = starts_a.recv().await.unwrap();
        let waiter = b.submit("k", "waiter", (), Queue).unwrap();
        waiting(&b, &mut starts_b, "k").await;

        b.shutdown().await;
        let done = waiter.wait().await.unwrap();
        assert_eq!(done.attempts, 0);
        assert!(matches!(done.result, Err(TaskError::Cancelled { .. })));
        assert!(b.active().is_empty());
        release.send(()).unwrap();
        assert!(owner.wait().await.unwrap().result.is_ok());
        let next = a.submit("k", "next", (), Queue).unwrap();
        starts_a.recv().await.unwrap().send(()).unwrap();
        assert!(next.wait().await.unwrap().result.is_ok());
        a.shutdown().await;
    })
    .await
    .unwrap();
}

#[tokio::test(start_paused = true)]
async fn shutdown_drains_only_its_own_queue_and_the_survivor_can_use_both_permits() {
    timeout(Duration::from_secs(10), async {
        let limit = ConcurrencyLimit::new(2).unwrap();
        let (a, mut starts_a) = worker(&limit);
        let (b, mut starts_b) = worker(&limit);
        let owner = a.submit("k", "owner", (), Queue).unwrap();
        let held = starts_a.recv().await.unwrap();
        let queued = a.submit("k", "queued", (), Queue).unwrap();
        let first = b.submit("k", "same key", (), Queue).unwrap();
        let release_first = starts_b.recv().await.unwrap();
        let second = b.submit("other", "waiting", (), Queue).unwrap();
        waiting(&b, &mut starts_b, "other").await;

        a.shutdown().await;
        assert!(held.is_closed());
        assert!(matches!(
            owner.wait().await.unwrap().result,
            Err(TaskError::Cancelled { .. })
        ));
        assert_eq!(queued.wait().await.unwrap_err(), Error::Cancelled);
        assert!(starts_a.try_recv().is_err());
        assert_eq!(
            a.submit("k", "closed", (), Queue).unwrap_err(),
            Error::Closed
        );

        // Both start before either returns, despite the local setting of one.
        let release_second = starts_b.recv().await.unwrap();
        release_first.send(()).unwrap();
        release_second.send(()).unwrap();
        assert!(first.wait().await.unwrap().result.is_ok());
        assert!(second.wait().await.unwrap().result.is_ok());
        b.shutdown().await;
    })
    .await
    .unwrap();
}

#[tokio::test(start_paused = true)]
async fn cancelled_waiter_and_dropped_owner_leave_the_permit_reusable() {
    timeout(Duration::from_secs(10), async {
        let limit = ConcurrencyLimit::new(1).unwrap();
        let (a, mut starts_a) = worker(&limit);
        let (b, mut starts_b) = worker(&limit);
        let owner = a.submit("k", "owner", (), Queue).unwrap();
        let held = starts_a.recv().await.unwrap();
        let cancelled = b.submit("k", "cancelled", (), Queue).unwrap();
        waiting(&b, &mut starts_b, "k").await;
        cancelled.cancel();
        assert_eq!(cancelled.wait().await.unwrap().attempts, 0);
        let next = b.submit("k", "next", (), Queue).unwrap();
        waiting(&b, &mut starts_b, "k").await;

        drop(a);
        assert!(matches!(
            owner.wait().await.unwrap().result,
            Err(TaskError::Cancelled { .. })
        ));
        assert!(held.is_closed());
        starts_b.recv().await.unwrap().send(()).unwrap();
        assert!(next.wait().await.unwrap().result.is_ok());
        b.shutdown().await;
    })
    .await
    .unwrap();
}
