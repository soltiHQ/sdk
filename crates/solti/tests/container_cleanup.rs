//! A detached owner keeps its resource and one agent slot until removal.
#![cfg(all(feature = "agent", feature = "container"))]

use solti::{
    Agent, Catalog, Context,
    agent::{AgentError, Failure, Phase, Request},
    container::{self, Engine, Template},
    runtime::observe,
};
use std::{fs, path::Path, sync::Arc, time::Duration};
use tokio::{
    sync::mpsc,
    time::{self, sleep, timeout},
};

const CLI: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/docker.sh");

enum Case {
    Replacement,
    Timeout,
    FailedRemoval,
}

fn catalog(dir: &Path) -> Catalog {
    let mut engine = Engine::new(CLI, 2).unwrap().env("TEST_DIR", dir);
    let image = format!("local/test@sha256:{}", "a".repeat(64));
    engine.allow("probe", Template::new(image)).unwrap();
    let engine = Arc::new(engine);
    let root = dir.to_owned();
    let mut catalog = Catalog::new();
    catalog
        .resource("ensure", 1, move |ctx: Context, _: ()| {
            let engine = engine.clone();
            let root = root.clone();
            async move {
                if ctx.key().as_str() == "host" {
                    if ctx.revision() == Some(1) {
                        container::run(&ctx, &engine, "probe").await?;
                    } else {
                        fs::write(root.join("next"), "").unwrap();
                    }
                }
                Ok::<_, container::Error>(root.join("removed").exists())
            }
        })
        .unwrap()
        .attempt_timeout(Duration::from_secs(5))
        .unwrap();
    catalog
}

async fn wait_for_removal(agent: &Agent, dir: &Path, expire: bool) {
    while !dir.join("removing").exists() {
        sleep(Duration::from_millis(5)).await;
    }
    if expire {
        // Expire only the outer attempt. The CLI has its own 15-second deadline.
        time::pause();
        time::advance(Duration::from_secs(6)).await;
        time::resume();
        while !agent.snapshot().submissions.is_empty() {
            tokio::task::yield_now().await;
        }
    }
}

async fn check(case: Case) {
    let dir = tempfile::tempdir().unwrap();
    let agent = Agent::builder(catalog(dir.path()))
        .max_concurrent_attempts(2)
        .grace(Duration::ZERO)
        .build()
        .await
        .unwrap();
    let apply = |id: &str, rev: u64| Request::apply(id, "ensure", 1, rev, ()).unwrap();
    let mut first = std::pin::pin!(agent.dispatch_and_wait(apply("host", 1)));
    tokio::select! {
        biased;
        result = &mut first => panic!("finished before removal: {result:?}"),
        () = std::future::ready(()) => (),
    }
    wait_for_removal(&agent, dir.path(), matches!(case, Case::Timeout)).await;
    assert!(!agent.is_saturated());

    let release = async {
        let other = agent.dispatch_and_wait(apply("other", 1)).await.unwrap();
        assert_eq!(other.phase, Phase::Ready);
        assert!(!dir.path().join("next").exists());
        tokio::select! {
            biased;
            result = &mut first => panic!("observer finished before removal: {result:?}"),
            () = std::future::ready(()) => (),
        }
        if matches!(case, Case::FailedRemoval) {
            fs::write(dir.path().join("fail"), "").unwrap();
        }
        fs::write(dir.path().join("release"), "").unwrap();
    };
    let (next, ()) = tokio::join!(biased; agent.dispatch_and_wait(apply("host", 2)), release);
    if matches!(case, Case::FailedRemoval) {
        assert!(matches!(first.await, Err(AgentError::Cleanup)));
        assert!(matches!(next, Err(AgentError::Cleanup)));
        assert!(matches!(
            agent.dispatch(apply("host", 3)).await,
            Err(AgentError::Cleanup)
        ));
        assert_eq!(
            agent
                .dispatch_and_wait(apply("other", 2))
                .await
                .unwrap()
                .phase,
            Phase::Ready
        );
        assert!(matches!(agent.shutdown().await, Err(AgentError::Cleanup)));
        assert!(!dir.path().join("next").exists());
    } else {
        assert!(matches!(first.await, Err(AgentError::Stale)));
        let status = next.unwrap();
        assert_eq!(status.revision, Some(2));
        assert_eq!(status.output, Some(serde_json::json!(true)));
        agent.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn replacement_waits_for_removal_even_with_zero_grace() {
    timeout(Duration::from_secs(15), check(Case::Replacement))
        .await
        .unwrap();
}

#[tokio::test]
async fn attempt_timeout_keeps_the_key_until_removal() {
    timeout(Duration::from_secs(15), check(Case::Timeout))
        .await
        .unwrap();
}

#[tokio::test]
async fn cleanup_holds_the_only_slot_but_queued_work_can_be_cancelled() {
    timeout(Duration::from_secs(15), check_full())
        .await
        .unwrap();
}

async fn check_full() {
    let dir = tempfile::tempdir().unwrap();
    let mut catalog = catalog(dir.path());
    let (started, mut starts) = mpsc::unbounded_channel();
    catalog
        .command("probe", 1, move |ctx: Context, _: ()| {
            started.send(ctx.key().as_str().to_owned()).unwrap();
            async { Ok::<_, ()>(()) }
        })
        .unwrap()
        .attempt_timeout(Duration::from_secs(1))
        .unwrap();
    let agent = Agent::builder(catalog)
        .max_concurrent_attempts(1)
        .build()
        .await
        .unwrap();
    let host = Request::apply("host", "ensure", 1, 1, ()).unwrap();
    agent.dispatch(host).await.unwrap();
    wait_for_removal(&agent, dir.path(), true).await;
    assert!(agent.is_saturated());

    // The runtime has admitted this attempt, but the agent slot is occupied.
    let queue = async |id: &str| {
        agent
            .dispatch(Request::run(id, "probe", 1, ()).unwrap())
            .await
            .unwrap();
        while !agent
            .snapshot()
            .submissions
            .iter()
            .any(|s| s.key.as_str() == id && s.phase == observe::Phase::Running)
        {
            tokio::task::yield_now().await;
        }
    };
    queue("skip").await;
    let cancel = agent.dispatch_and_wait(Request::cancel("skip").unwrap());
    let skipped = timeout(Duration::from_secs(1), cancel)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(skipped.phase, Phase::Cancelled);
    assert!(skipped.stop_requested);

    // Waiting longer than the operation deadline must consume no budget.
    queue("other").await;
    time::pause();
    time::advance(Duration::from_secs(2)).await;
    time::resume();
    assert_eq!(agent.status("other").await.unwrap().phase, Phase::Running);
    assert!(starts.try_recv().is_err());
    assert!(agent.is_saturated());
    fs::write(dir.path().join("release"), "").unwrap();
    assert_eq!(
        agent.wait_for("host").await.unwrap().failure,
        Some(Failure::Timeout)
    );
    assert_eq!(
        agent.wait_for("other").await.unwrap().phase,
        Phase::Succeeded
    );
    assert_eq!(starts.try_recv().unwrap(), "other");
    assert!(!agent.is_saturated());
    agent.shutdown().await.unwrap();
}

#[tokio::test]
async fn failed_removal_blocks_the_next_revision() {
    timeout(Duration::from_secs(15), check(Case::FailedRemoval))
        .await
        .unwrap();
}
