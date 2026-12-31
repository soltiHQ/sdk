//! Public lifecycle scenarios using the transport-independent API.
use std::future::pending;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering::SeqCst},
};
use std::time::Duration;

use serde_json::{Value, json};
use solti_agent::{
    Agent, AgentError, Catalog, Failure, HandlerError, Kind, Phase, Request, Status,
};
use solti_runtime::{Context, Record};
use tokio::sync::{Notify, mpsc};
use tokio::time::{advance, timeout};

const SECOND: Duration = Duration::from_secs(1);

fn run(id: &str, input: Value) -> Request {
    Request::Run {
        id: id.into(),
        operation: "sum".into(),
        version: 1,
        input,
    }
}

fn apply(revision: u64, input: Value) -> Request {
    Request::Apply {
        id: "quota".into(),
        operation: "ensure".into(),
        version: 1,
        revision,
        input,
    }
}

fn remove(revision: u64) -> Request {
    Request::Remove {
        id: "quota".into(),
        revision,
    }
}

fn status(id: &str) -> Request {
    Request::Status { id: id.into() }
}

async fn until(agent: &Agent, id: &str, phase: Phase) -> Status {
    for _ in 0..100 {
        let current = agent.dispatch(status(id)).await.unwrap();
        if current.phase == phase {
            return current;
        }
        tokio::task::yield_now().await;
    }
    panic!("did not reach {phase:?} for {id}")
}

#[tokio::test]
async fn validate_before_admission_and_route_exact_contracts() {
    let mut catalog = Catalog::new();
    async fn sum(_: Context, n: u32) -> Result<u32, ()> {
        Ok(n + 1)
    }
    catalog.command("sum", 1, sum).unwrap();
    catalog.command("sum", 2, sum).unwrap();
    assert!(matches!(
        catalog.resource("sum", 1, sum),
        Err(AgentError::Duplicate)
    ));
    assert!(matches!(
        catalog.command("", 1, sum),
        Err(AgentError::InvalidRequest)
    ));
    assert!(matches!(
        catalog.command("sum", 0, sum),
        Err(AgentError::InvalidRequest)
    ));

    let agent = Agent::builder(catalog)
        .payload_limit(16)
        .build()
        .await
        .unwrap();
    assert_eq!(agent.capabilities().len(), 2);
    assert_eq!(agent.capabilities()[0].kind, Kind::Command);
    assert_eq!(agent.capabilities()[1].version, 2);
    assert!(matches!(
        agent.dispatch(run("bad id", json!(0))).await,
        Err(AgentError::InvalidRequest)
    ));
    assert!(matches!(
        agent.dispatch(run("a", json!("x".repeat(15)))).await,
        Err(AgentError::PayloadLimit)
    ));
    assert!(matches!(
        agent.dispatch(run("a", json!("x"))).await,
        Err(AgentError::InvalidInput(_))
    ));
    let mut unsupported = run("a", json!(2));
    if let Request::Run { version, .. } = &mut unsupported {
        *version = 3;
    }
    assert!(matches!(
        agent.dispatch(unsupported).await,
        Err(AgentError::Unsupported)
    ));
    let mut resource = apply(1, json!(2));
    if let Request::Apply { operation, .. } = &mut resource {
        *operation = "sum".into();
    }
    assert!(matches!(
        agent.dispatch(resource).await,
        Err(AgentError::Unsupported)
    ));
    assert!(matches!(
        agent.dispatch(status("a")).await,
        Err(AgentError::NotFound)
    ));
    assert_eq!(
        agent.dispatch(run("a", json!(3))).await.unwrap().phase,
        Phase::Running
    );
    assert_eq!(
        until(&agent, "a", Phase::Succeeded).await.output,
        Some(json!(4))
    );
    agent.shutdown().await.unwrap();
}

#[tokio::test]
async fn command_deduplication_conflict_and_eviction() {
    let count = Arc::new(AtomicUsize::new(0));
    let mut catalog = Catalog::new();
    let calls = count.clone();
    catalog
        .command("sum", 1, move |_: Context, _: u32| {
            let call = calls.fetch_add(1, SeqCst);
            async move { Ok::<_, ()>(call) }
        })
        .unwrap();
    let agent = Agent::builder(catalog)
        .max_commands(1)
        .build()
        .await
        .unwrap();
    let cmd = run("one", json!(1));
    let (a, b) = tokio::join!(agent.dispatch(cmd.clone()), agent.dispatch(cmd.clone()));
    a.unwrap();
    b.unwrap();
    let terminal = until(&agent, "one", Phase::Succeeded).await;
    assert_eq!(terminal.output, Some(json!(0)));
    assert_eq!(agent.dispatch(cmd.clone()).await.unwrap(), terminal);
    assert!(matches!(
        agent.dispatch(run("one", json!(2))).await,
        Err(AgentError::Conflict)
    ));
    assert_eq!(count.load(SeqCst), 1);
    agent.dispatch(run("two", json!(2))).await.unwrap();
    until(&agent, "two", Phase::Succeeded).await;
    let retained = agent.commands().await.unwrap();
    assert_eq!(retained.len(), 1);
    assert_eq!(retained[0].id, "two");
    assert!(matches!(
        agent.dispatch(status("one")).await,
        Err(AgentError::NotFound)
    ));
    agent.dispatch(cmd).await.unwrap();
    assert_eq!(
        until(&agent, "one", Phase::Succeeded).await.output,
        Some(json!(2))
    );
    agent.shutdown().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn commands_list_active_and_completed_work_in_id_order() {
    let mut catalog = Catalog::new();
    let (tx, mut started) = mpsc::unbounded_channel();
    catalog
        .command("sum", 1, move |_: Context, n: u32| {
            let tx = tx.clone();
            async move {
                if n == 0 {
                    tx.send(()).unwrap();
                    pending::<()>().await;
                }
                Ok::<_, ()>(n)
            }
        })
        .unwrap();
    let agent = Agent::builder(catalog).build().await.unwrap();
    assert!(agent.commands().await.unwrap().is_empty());
    agent.dispatch_and_wait(run("z", json!(1))).await.unwrap();
    agent.dispatch(run("a", json!(0))).await.unwrap();
    started.recv().await.unwrap();
    agent.dispatch(Request::cancel("a").unwrap()).await.unwrap();
    agent.dispatch(remove(1)).await.unwrap();

    let rows = agent.commands().await.unwrap();
    assert!(rows.iter().all(|c| !c.cleanup_failed));
    let view: Vec<_> = rows
        .iter()
        .map(|c| (c.id.as_str(), c.phase, c.stop_requested))
        .collect();
    assert_eq!(
        view,
        [("a", Phase::Stopping, true), ("z", Phase::Succeeded, false)]
    );
    agent.shutdown().await.unwrap();
    assert!(matches!(agent.commands().await, Err(AgentError::Closed)));
}

#[tokio::test]
async fn commands_distinguish_unconfirmed_cleanup_from_running_work() {
    let mut catalog = Catalog::new();
    catalog
        .command("sum", 1, |ctx: Context, _: u32| async move {
            let (report, _) = ctx.register_cleanup(()).unwrap().unwrap();
            report(false);
            Ok::<_, ()>(())
        })
        .unwrap();
    let agent = Agent::builder(catalog).build().await.unwrap();
    assert!(matches!(
        agent.dispatch_and_wait(run("a", json!(1))).await,
        Err(AgentError::Cleanup)
    ));
    let rows = agent.commands().await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].id, "a");
    assert!(rows[0].cleanup_failed);
    assert!(matches!(agent.status("a").await, Err(AgentError::Cleanup)));
    assert!(matches!(agent.shutdown().await, Err(AgentError::Cleanup)));
}

#[tokio::test(start_paused = true)]
async fn active_commands_are_never_evicted_and_cancel_releases_a_permit() {
    let mut catalog = Catalog::new();
    let (tx, mut started) = mpsc::unbounded_channel();
    catalog
        .command("sum", 1, move |ctx: Context, input: u32| {
            let tx = tx.clone();
            async move {
                tx.send(input).unwrap();
                if input == 1 {
                    ctx.cancelled().await;
                    pending::<()>().await;
                }
                Ok::<_, ()>(input)
            }
        })
        .unwrap();
    let agent = Agent::builder(catalog)
        .max_commands(2)
        .max_concurrent_attempts(1)
        .grace(SECOND)
        .build()
        .await
        .unwrap();
    assert!(!agent.is_saturated());
    agent.dispatch(run("one", json!(1))).await.unwrap();
    assert_eq!(started.recv().await, Some(1));
    assert!(agent.is_saturated());
    agent.dispatch(run("two", json!(2))).await.unwrap();
    assert!(matches!(
        agent.dispatch(run("three", json!(3))).await,
        Err(AgentError::Capacity)
    ));
    assert!(started.try_recv().is_err());
    let stop = Request::Cancel { id: "one".into() };
    assert_eq!(
        agent.dispatch(stop.clone()).await.unwrap().phase,
        Phase::Stopping
    );
    advance(2 * SECOND).await;
    assert_eq!(timeout(SECOND, started.recv()).await.unwrap(), Some(2));
    until(&agent, "one", Phase::Cancelled).await;
    assert_eq!(agent.dispatch(stop).await.unwrap().phase, Phase::Cancelled);
    until(&agent, "two", Phase::Succeeded).await;
    assert!(!agent.is_saturated());
    let (a, b) = tokio::join!(agent.shutdown(), agent.shutdown());
    a.unwrap();
    b.unwrap();
    assert!(matches!(
        agent.dispatch(status("one")).await,
        Err(AgentError::Closed)
    ));
}

#[tokio::test(start_paused = true)]
async fn periodic_checks_repair_drift_and_release_capacity_between_attempts() {
    let actual = Arc::new(AtomicUsize::new(0));
    let mut catalog = Catalog::new();
    let worker = actual.clone();
    catalog
        .resource("ensure", 1, move |ctx: Context, wanted: usize| {
            let state = worker.clone();
            async move {
                ctx.emit("check");
                Ok::<_, ()>(state.swap(wanted, SeqCst))
            }
        })
        .unwrap();
    catalog
        .command("sum", 1, |_: Context, _: ()| async { Ok::<_, ()>(()) })
        .unwrap();
    let output = Arc::new(Mutex::new(Vec::new()));
    let sink = output.clone();
    let agent = Agent::builder(catalog)
        .max_concurrent_attempts(1)
        .max_resources(1)
        .reconcile_interval(SECOND)
        .output(move |r: Record<'_>| {
            sink.lock()
                .unwrap()
                .push((r.key.as_str().to_owned(), r.revision))
        })
        .build()
        .await
        .unwrap();
    let request = apply(1, json!(7));
    agent.dispatch(request.clone()).await.unwrap();
    let ready = until(&agent, "quota", Phase::Ready).await;
    assert_eq!(ready.output, Some(json!(0)));
    assert_eq!(agent.dispatch(request).await.unwrap(), ready);
    assert!(matches!(
        agent.dispatch(apply(1, json!(8))).await,
        Err(AgentError::Conflict)
    ));
    assert!(matches!(
        agent.dispatch(apply(2, json!("invalid"))).await,
        Err(AgentError::InvalidInput(_))
    ));
    assert_eq!(agent.dispatch(status("quota")).await.unwrap(), ready);
    agent.dispatch(run("one", Value::Null)).await.unwrap();
    let unit = until(&agent, "one", Phase::Succeeded).await;
    assert_eq!(unit.output, Some(Value::Null));
    assert_eq!(
        serde_json::from_value::<Status>(serde_json::to_value(&unit).unwrap()).unwrap(),
        unit
    );
    assert_eq!(actual.swap(9, SeqCst), 7);
    let (_, mut events) = agent.subscribe();
    advance(SECOND).await;
    timeout(SECOND, events.recv()).await.unwrap().unwrap();
    let refreshed = agent.wait_for("quota").await.unwrap();
    assert_eq!(actual.load(SeqCst), 7);
    assert_eq!(refreshed.phase, Phase::Ready);
    assert_eq!(refreshed.output, Some(json!(9)));
    assert_eq!(refreshed.revision, Some(1));
    assert_eq!(*output.lock().unwrap(), vec![("quota".into(), Some(1)); 2]);

    let removed = agent.dispatch(remove(3)).await.unwrap();
    assert_eq!(removed.phase, Phase::Removed);
    assert_eq!(agent.dispatch(remove(3)).await.unwrap(), removed);
    assert!(matches!(
        agent.dispatch(apply(2, json!(8))).await,
        Err(AgentError::Stale)
    ));
    assert!(matches!(
        agent.dispatch(apply(3, json!(8))).await,
        Err(AgentError::Conflict)
    ));
    assert!(matches!(
        agent
            .dispatch(Request::Remove {
                id: "other".into(),
                revision: 1
            })
            .await,
        Err(AgentError::Capacity)
    ));
    advance(3 * SECOND).await;
    assert_eq!(agent.dispatch(status("quota")).await.unwrap(), removed);
    assert_eq!(output.lock().unwrap().len(), 2);
    agent.dispatch(apply(4, json!(10))).await.unwrap();
    assert_eq!(until(&agent, "quota", Phase::Ready).await.revision, Some(4));
    assert_eq!(actual.load(SeqCst), 10);
    agent.shutdown().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn rechecks_preserve_status_until_waiters_receive_the_new_result() -> Result<(), AgentError> {
    let (started, mut passes) = mpsc::unbounded_channel();
    let mut catalog = Catalog::new();
    catalog.resource("ensure", 1, move |_: Context, _: ()| {
        let (finish, result) = tokio::sync::oneshot::channel::<Result<u32, ()>>();
        started.send(finish).unwrap();
        async move { result.await.unwrap() }
    })?;
    let agent = Agent::builder(catalog)
        .reconcile_interval(10 * SECOND)
        .build()
        .await?;
    let request = apply(1, Value::Null);
    let mut last = agent.dispatch(request.clone()).await?;
    assert_eq!(last.phase, Phase::Running);

    for (result, phase, output, failure) in [
        (Ok(1), Phase::Ready, Some(json!(1)), None),
        (Err(()), Phase::Failed, None, Some(Failure::Application)),
        (Ok(3), Phase::Ready, Some(json!(3)), None),
    ] {
        let finish = timeout(11 * SECOND, passes.recv()).await.unwrap().unwrap();
        // The status read goes through the same inbox after both waiters.
        let mut wait = std::pin::pin!(agent.wait_for("quota"));
        let mut replay = std::pin::pin!(agent.dispatch_and_wait(request.clone()));
        tokio::select! {
            biased;
            r = &mut wait => panic!("wait_for returned early: {r:?}"),
            r = &mut replay => panic!("duplicate apply returned early: {r:?}"),
            r = agent.status("quota") => assert_eq!(r?, last),
        }
        finish.send(result).unwrap();
        last = timeout(SECOND, wait).await.unwrap()?;
        assert_eq!(timeout(SECOND, replay).await.unwrap()?, last);
        assert_eq!(last.revision, Some(1));
        assert_eq!(last.phase, phase);
        assert_eq!(last.output, output);
        assert_eq!(last.failure, failure);

        assert_eq!(
            timeout(SECOND, agent.wait_for("quota")).await.unwrap()?,
            last
        );
        let idle = agent.dispatch_and_wait(request.clone());
        assert_eq!(timeout(SECOND, idle).await.unwrap()?, last);
    }
    agent.shutdown().await
}

#[tokio::test(start_paused = true)]
async fn updates_coalesce_while_previous_revision_cleans_up() {
    let (tx, mut events) = mpsc::unbounded_channel();
    let gate = Arc::new(Notify::new());
    let release = gate.clone();
    let mut catalog = Catalog::new();
    catalog
        .resource("ensure", 1, move |ctx: Context, input: u32| {
            let tx = tx.clone();
            let gate = gate.clone();
            async move {
                tx.send(ctx.revision().unwrap()).unwrap();
                if input == 1 {
                    ctx.cancelled().await;
                    gate.notified().await;
                }
                Ok::<_, ()>(input)
            }
        })
        .unwrap();
    let agent = Agent::builder(catalog).build().await.unwrap();
    agent.dispatch(apply(1, json!(1))).await.unwrap();
    assert_eq!(events.recv().await, Some(1));
    agent.dispatch(apply(2, json!(2))).await.unwrap();
    assert_eq!(
        agent.dispatch(remove(3)).await.unwrap().phase,
        Phase::Stopping
    );
    agent.dispatch(apply(4, json!(4))).await.unwrap();
    assert!(events.try_recv().is_err());
    release.notify_one();
    assert_eq!(timeout(SECOND, events.recv()).await.unwrap(), Some(4));
    let ready = until(&agent, "quota", Phase::Ready).await;
    assert_eq!(ready.revision, Some(4));
    assert_eq!(ready.output, Some(json!(4)));
    agent.shutdown().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn attempt_timeout_is_local_to_one_operation_version() -> Result<(), AgentError> {
    async fn work(_: Context, (): ()) -> Result<(), ()> {
        tokio::time::sleep(2 * SECOND).await;
        Ok(())
    }
    let mut catalog = Catalog::new();
    assert!(matches!(
        catalog
            .command("work", 1, work)?
            .attempt_timeout(Duration::ZERO),
        Err(AgentError::InvalidConfig(_))
    ));
    catalog.command("work", 1, work)?.attempt_timeout(SECOND)?;
    catalog
        .command("work", 2, work)?
        .attempt_timeout(3 * SECOND)?;
    catalog.command("work", 3, work)?;
    let agent = Agent::builder(catalog).build().await?;
    for (version, phase) in [
        (1, Phase::Failed),
        (2, Phase::Succeeded),
        (3, Phase::Succeeded),
    ] {
        let request = Request::run(version.to_string(), "work", version, ()).unwrap();
        assert_eq!(agent.dispatch_and_wait(request).await?.phase, phase);
    }
    agent.shutdown().await
}

#[tokio::test(start_paused = true)]
async fn classified_failures_keep_secrets_out_of_responses() {
    let mut catalog = Catalog::new();
    catalog
        .command("sum", 1, |_: Context, n: u32| async move {
            match n {
                1 => Err("private error"),
                2 => Ok("private output"),
                _ => pending().await,
            }
        })
        .unwrap()
        .attempt_timeout(SECOND)
        .unwrap();
    let agent = Agent::builder(catalog)
        .payload_limit(4)
        .build()
        .await
        .unwrap();
    for (n, failure) in [
        (1, Failure::Application),
        (2, Failure::OutputLimit),
        (3, Failure::Timeout),
    ] {
        let id = n.to_string();
        let failed = timeout(2 * SECOND, agent.dispatch_and_wait(run(&id, json!(n))))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(failed.phase, Phase::Failed);
        assert_eq!(failed.failure, Some(failure));
        assert!(!serde_json::to_string(&failed).unwrap().contains("private"));
    }
    assert!(!format!("{:?}", run("a", json!("private input"))).contains("private"));
    agent.shutdown().await.unwrap();
}

#[tokio::test]
async fn cancellation_preserves_cooperative_result_and_stop_signal() {
    let mut catalog = Catalog::new();
    let ready = Arc::new(Notify::new());
    let signal = ready.clone();
    catalog
        .command("sum", 1, move |ctx: Context, _: ()| {
            let signal = signal.clone();
            async move {
                signal.notify_one();
                ctx.cancelled().await;
                Ok::<_, ()>("clean")
            }
        })
        .unwrap();
    let agent = Agent::builder(catalog).build().await.unwrap();
    agent.dispatch(run("one", Value::Null)).await.unwrap();
    timeout(SECOND, ready.notified()).await.unwrap();
    let receipt = agent
        .dispatch(Request::Cancel { id: "one".into() })
        .await
        .unwrap();
    assert!(receipt.stop_requested);
    let done = until(&agent, "one", Phase::Succeeded).await;
    assert!(done.stop_requested);
    assert_eq!(done.output, Some(json!("clean")));
    agent.shutdown().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn failed_convergence_retries_at_next_pass_only() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let counter = attempts.clone();
    let mut catalog = Catalog::new();
    catalog
        .resource("ensure", 1, move |_: Context, _: ()| {
            let n = counter.fetch_add(1, SeqCst);
            async move {
                if n == 0 {
                    Err(HandlerError::Code("offline"))
                } else {
                    Ok(())
                }
            }
        })
        .unwrap();
    let agent = Agent::builder(catalog)
        .reconcile_interval(SECOND)
        .build()
        .await
        .unwrap();
    agent.dispatch(apply(1, Value::Null)).await.unwrap();
    let failure = until(&agent, "quota", Phase::Failed).await;
    assert_eq!(failure.failure, Some(Failure::Application));
    assert_eq!(
        failure.application_code.as_ref().unwrap().as_str(),
        "offline"
    );
    assert_eq!(
        agent.dispatch(apply(1, Value::Null)).await.unwrap(),
        failure
    );
    assert_eq!(attempts.load(SeqCst), 1);
    advance(SECOND).await;
    let recovered = until(&agent, "quota", Phase::Ready).await;
    assert!(recovered.failure.is_none());
    assert!(recovered.application_code.is_none());
    assert_eq!(attempts.load(SeqCst), 2);
    agent.shutdown().await.unwrap();
}

#[tokio::test]
async fn bound_payload_depth_before_dispatch_and_before_recording_results() {
    fn nested(n: usize) -> Value {
        (0..n).fold(Value::Null, |v, _| Value::Array(vec![v]))
    }
    let mut catalog = Catalog::new();
    catalog
        .command("sum", 1, |_: Context, _: Value| async {
            Ok::<_, ()>(nested(65))
        })
        .unwrap();
    let agent = Agent::builder(catalog).build().await.unwrap();
    assert!(matches!(
        agent.dispatch(run("one", nested(65))).await,
        Err(AgentError::PayloadLimit)
    ));
    agent.dispatch(run("one", nested(64))).await.unwrap();
    assert_eq!(
        until(&agent, "one", Phase::Failed).await.failure,
        Some(Failure::OutputLimit)
    );
    agent.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_stop_does_not_hide_an_unrelated_error() -> Result<(), AgentError> {
    let mut catalog = Catalog::new();
    let ready = Arc::new(Notify::new());
    let signal = ready.clone();
    catalog.command("sum", 1, move |ctx: Context, mode: String| {
        let signal = signal.clone();
        async move {
            if mode == "stop" || mode == "error" {
                signal.notify_one();
                ctx.cancelled().await;
            }
            Err::<(), _>(match mode.as_str() {
                "error" => HandlerError::Code("disk_full"),
                "bad" => HandlerError::Code("private details"),
                _ => HandlerError::Cancelled,
            })
        }
    })?;
    let agent = Agent::builder(catalog).build().await?;
    for mode in ["stop", "error", "spurious", "bad"] {
        agent.dispatch(run(mode, json!(mode))).await?;
        if mode == "stop" || mode == "error" {
            timeout(SECOND, ready.notified()).await.unwrap();
            agent.dispatch(Request::cancel(mode).unwrap()).await?;
        }
        let done = agent.wait_for(mode).await?;
        assert_eq!(done.stop_requested, matches!(mode, "stop" | "error"));
        if mode == "stop" {
            assert_eq!(done.phase, Phase::Cancelled);
            assert_eq!(done.failure, None);
        } else {
            assert_eq!(done.phase, Phase::Failed);
            assert_eq!(done.failure, Some(Failure::Application));
        }
        assert_eq!(
            done.application_code.as_ref().map(|c| c.as_str()),
            (mode == "error").then_some("disk_full")
        );
    }
    agent.shutdown().await
}
