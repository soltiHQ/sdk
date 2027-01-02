//! End-to-end replacement through the public agent, process and output APIs.
#![cfg(all(feature = "agent", feature = "process", feature = "test-util"))]

use std::time::Duration;

use serde_json::json;
use solti::{
    Agent, Catalog, Context,
    agent::{Failure, Phase, Request},
    process::{self, Allowlist, Command},
    runtime::{Output, Record},
    test_util::Recorder,
};
use tokio::{sync::mpsc, time::timeout};

fn apply(revision: u64, operation: &str) -> Request {
    Request::Apply {
        id: "host".into(),
        operation: "ensure".into(),
        version: 1,
        revision,
        input: json!(operation),
    }
}

#[tokio::test]
async fn attempt_timeout_reaps_before_reply_and_retry() -> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let started = directory.path().join("started");
    // Ignore TERM so the process owns its only slot through the entire grace period.
    let command = Command::new("/bin/sh")
        .args(["-c", "trap '' TERM; >started; exec /bin/sleep 10"])
        .current_dir(directory.path())
        .grace(Duration::from_millis(250));
    let local = process::Local::new(1)?;
    let executor = local.clone();
    let (tx, mut rx) = mpsc::channel(1);
    let mut catalog = Catalog::new();
    catalog
        .resource("ensure", 1, move |ctx: Context, _: String| {
            let retry = started.is_file();
            if retry {
                let _ = tx.try_send(executor.available());
            }
            let local = executor.clone();
            let cmd = command.clone();
            async move {
                if !retry {
                    process::run_with(&ctx, &local, &cmd).await?.check()?;
                }
                Ok::<_, process::Error>(())
            }
        })?
        .attempt_timeout(Duration::from_millis(500))?;
    let agent = Agent::builder(catalog)
        .reconcile_interval(Duration::from_millis(10))
        .build()
        .await?;

    let limit = Duration::from_secs(5);
    let status = timeout(limit, agent.dispatch_and_wait(apply(1, "old"))).await??;
    let at_reply = local.available();
    let at_retry = timeout(limit, rx.recv()).await?;
    agent.shutdown().await?;
    assert_eq!(status.failure, Some(Failure::Timeout));
    assert_eq!(at_reply, 1);
    assert_eq!(at_retry, Some(1));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn new_revision_waits_for_cleanup_of_the_previous_process() {
    let directory = tempfile::tempdir().unwrap();
    let command = |script: &str| {
        Command::new("/bin/sh")
            .args(["-c", script])
            .current_dir(directory.path())
            .grace(Duration::from_millis(300))
            .timeout(Duration::from_secs(5))
    };
    let mut policy = Allowlist::new();
    policy
        .allow(
            "old",
            command(
                r#"
        trap '/bin/sleep 0.03; echo released > lock; echo released; exit 0' TERM
        echo held > lock
        /bin/sleep 10 &
        echo ready
        wait
    "#,
            ),
        )
        .unwrap();
    policy
        .allow(
            "new",
            command(
                r#"
        read state < lock
        [ "$state" = released ] || exit 17
        echo installed
    "#,
            ),
        )
        .unwrap();

    let mut catalog = Catalog::new();
    catalog
        .resource("ensure", 1, move |ctx: Context, name: String| {
            let cmd = policy.resolve(&name).cloned();
            async move {
                process::run(&ctx, &cmd?).await?.check()?;
                Ok::<_, process::Error>(name)
            }
        })
        .unwrap();

    let logs = Recorder::default();
    let (tx, mut rx) = mpsc::channel(1);
    let output = Output::new(logs.clone()).tee(move |r: Record<'_>| {
        if r.bytes == b"ready" {
            tx.try_send(()).unwrap();
        }
    });
    let agent = Agent::builder(catalog)
        .output(output)
        .max_concurrent_attempts(1)
        .build()
        .await
        .unwrap();

    let result = timeout(Duration::from_secs(7), async {
        agent.dispatch(apply(1, "old")).await.unwrap();
        rx.recv().await.unwrap();
        agent.dispatch(apply(2, "new")).await.unwrap();
        loop {
            let status = agent
                .dispatch(Request::Status { id: "host".into() })
                .await
                .unwrap();
            if status.phase != Phase::Running {
                break status;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    agent.shutdown().await.unwrap();
    let status = result.unwrap();
    assert_eq!(status.phase, Phase::Ready);
    assert_eq!(status.revision, Some(2));
    assert_eq!(status.output, Some(json!("new")));
    let observed: Vec<_> = logs
        .take()
        .into_iter()
        .filter(|r| r.stream == solti::runtime::Stream::Stdout)
        .map(|r| (r.revision.unwrap(), String::from_utf8(r.bytes).unwrap()))
        .collect();
    assert_eq!(
        observed,
        [
            (1, "ready".into()),
            (1, "released".into()),
            (2, "installed".into())
        ]
    );
}

#[tokio::test]
async fn finishing_a_handler_stops_all_owners_but_does_not_wait_for_context_clones() {
    let local = process::Local::new(2).unwrap();
    let groups = local.clone();
    let (saved, mut contexts) = mpsc::channel(1);
    let mut catalog = Catalog::new();
    catalog
        .command("work", 1, move |ctx: Context, _: ()| {
            let local = groups.clone();
            saved.try_send(ctx.clone()).unwrap();
            async move {
                let (ready, mut started) = mpsc::channel(2);
                for grace in [20, 200] {
                    let (ctx, local, ready) = (ctx.clone(), local.clone(), ready.clone());
                    tokio::spawn(async move {
                        let cmd = Command::new("/bin/sh")
                            .args(["-c", "trap '' TERM; echo ready; exec /bin/sleep 10"])
                            .grace(Duration::from_millis(grace));
                        let _ = process::inspect_with(&ctx, &local, &cmd, |_, _| {
                            ready.try_send(()).unwrap();
                        })
                        .await;
                    });
                }
                started.recv().await.unwrap();
                started.recv().await.unwrap();
                Ok::<_, ()>(())
            }
        })
        .unwrap();
    let agent = Agent::builder(catalog).build().await.unwrap();
    let request = Request::run("job", "work", 1, ()).unwrap();
    let done = timeout(Duration::from_secs(4), agent.dispatch_and_wait(request))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(done.phase, Phase::Succeeded);
    assert_eq!(local.available(), 2);
    let stale = contexts.recv().await.unwrap();
    assert!(matches!(
        process::run(&stale, &Command::new("/bin/true")).await,
        Err(process::Error::Cancelled)
    ));
    agent.shutdown().await.unwrap();
}

#[tokio::test]
async fn direct_process_cancellation_is_not_an_application_error()
-> Result<(), Box<dyn std::error::Error>> {
    let mut catalog = Catalog::new();
    catalog.command("wait", 1, |ctx: Context, (): ()| async move {
        let command = Command::new("/bin/sh")
            .args(["-c", "echo ready; exec /bin/sleep 10"])
            .grace(Duration::from_millis(50));
        process::run(&ctx, &command).await?.check()
    })?;
    let (tx, mut ready) = mpsc::channel(1);
    let agent = Agent::builder(catalog)
        .output(move |record: Record<'_>| {
            if record.bytes == b"ready" {
                let _ = tx.try_send(());
            }
        })
        .build()
        .await?;
    agent.dispatch(Request::run("job", "wait", 1, ())?).await?;
    assert_eq!(
        timeout(Duration::from_secs(3), ready.recv()).await?,
        Some(())
    );
    let done = agent.dispatch_and_wait(Request::cancel("job")?).await?;
    agent.shutdown().await?;
    assert!(done.stop_requested);
    assert_eq!(done.phase, Phase::Cancelled);
    assert!(done.failure.is_none());
    Ok(())
}
