//! A detached container owner must fence only its resource until removal.
#![cfg(all(feature = "agent", feature = "container"))]

use solti::{
    Agent, Catalog, Context,
    agent::{AgentError, Phase, Request},
    container::{self, Engine, Template},
};
use std::{fs, os::unix::fs::PermissionsExt, sync::Arc, time::Duration};
use tokio::time::{self, sleep, timeout};

const CLI: &str = r#"#!/bin/sh
set -eu
cd "$TEST_DIR"
case "$2" in
    create) echo 0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef ;;
    start) ;;
    inspect) echo exited:0 ;;
    rm)
        : > removing
        while [ ! -f release ]; do /bin/sleep 0.01; done
        [ ! -f fail ] || exit 1
        : > removed ;;
    *) exit 2 ;;
esac
"#;

enum Case {
    Replacement,
    Timeout,
    FailedRemoval,
}

async fn check(case: Case) {
    let dir = tempfile::tempdir().unwrap();
    let cli = dir.path().join("cli");
    fs::write(&cli, CLI).unwrap();
    fs::set_permissions(&cli, fs::Permissions::from_mode(0o700)).unwrap();
    let mut engine = Engine::new(cli, 2).unwrap().env("TEST_DIR", dir.path());
    let image = format!("local/test@sha256:{}", "a".repeat(64));
    engine.allow("probe", Template::new(image)).unwrap();
    let engine = Arc::new(engine);
    let root = dir.path().to_owned();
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
    let agent = Agent::builder(catalog)
        .max_concurrent_attempts(1)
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
    while !dir.path().join("removing").exists() {
        sleep(Duration::from_millis(5)).await;
    }
    if matches!(case, Case::Timeout) {
        // Expire only the outer attempt. The CLI has its own 15-second deadline.
        time::pause();
        time::advance(Duration::from_secs(6)).await;
        time::resume();
        while !agent.snapshot().submissions.is_empty() {
            tokio::task::yield_now().await;
        }
    }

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
async fn failed_removal_blocks_the_next_revision() {
    timeout(Duration::from_secs(15), check(Case::FailedRemoval))
        .await
        .unwrap();
}
