//! Concurrent delivery through public APIs with a bounded pool of workers.
#![cfg(feature = "agent")]

use solti::{
    Agent, Catalog, Context,
    agent::{Phase, Request},
};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering::SeqCst},
};
use std::time::Duration;
use tokio::{sync::Semaphore, task::JoinSet, time::timeout};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_redelivery_runs_each_retained_id_once_under_a_shared_limit() {
    const KEYS: usize = 64;
    const COPIES: usize = 4;
    const LIMIT: usize = 4;

    let calls = Arc::new([const { AtomicUsize::new(0) }; KEYS]);
    let started = Arc::new(Semaphore::new(0));
    let release = Arc::new(Semaphore::new(0));
    let mut registry = Catalog::new();
    let count = calls.clone();
    let ready = started.clone();
    let gate = release.clone();
    registry
        .command("check", 1, move |_: Context, index: usize| {
            let (count, ready, gate) = (count.clone(), ready.clone(), gate.clone());
            async move {
                count[index].fetch_add(1, SeqCst);
                ready.add_permits(1);
                gate.acquire().await.unwrap().forget();
                Ok::<_, ()>(index)
            }
        })
        .unwrap();
    let agent = Agent::builder(registry)
        .max_commands(KEYS)
        .max_concurrent_attempts(LIMIT)
        .queue_capacity(KEYS * COPIES)
        .build()
        .await
        .unwrap();

    let run = async {
        let mut clients = JoinSet::new();
        for _ in 0..COPIES {
            for index in 0..KEYS {
                let client = agent.clone();
                clients.spawn(async move {
                    client
                        .dispatch(Request::Run {
                            id: index.to_string(),
                            operation: "check".into(),
                            version: 1,
                            input: index.into(),
                        })
                        .await
                        .unwrap()
                        .phase
                });
            }
        }
        while let Some(receipt) = clients.join_next().await {
            assert_eq!(receipt.unwrap(), Phase::Running);
        }
        started.acquire_many(LIMIT as u32).await.unwrap().forget();
        assert_eq!(agent.snapshot().submissions.len(), KEYS);
        assert_eq!(calls.iter().map(|v| v.load(SeqCst)).sum::<usize>(), LIMIT);
        release.add_permits(KEYS);
        for i in 0..KEYS {
            loop {
                let current = agent
                    .dispatch(Request::Status { id: i.to_string() })
                    .await
                    .unwrap();
                if current.phase != Phase::Running {
                    assert_eq!(current.phase, Phase::Succeeded);
                    assert_eq!(current.output, Some(i.into()));
                    break;
                }
                tokio::task::yield_now().await;
            }
        }
    };
    timeout(Duration::from_secs(5), run).await.unwrap();
    agent.shutdown().await.unwrap();
    assert!(calls.iter().all(|v| v.load(SeqCst) == 1));
}
