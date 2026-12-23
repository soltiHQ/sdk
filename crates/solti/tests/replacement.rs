//! End-to-end replacement through the public agent, process and output APIs.
#![cfg(all(feature = "agent", feature = "process", feature = "test-util"))]

use std::time::Duration;

use serde_json::json;
use solti::{
    Agent, Catalog, Context,
    agent::{Phase, Request},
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
