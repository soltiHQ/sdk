//! Host policy and generation-bound completion semantics.
use serde_json::json;
use solti_agent::{Agent, AgentError, Catalog, Failure, Phase, Request};
use solti_runtime::Context;
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst},
    },
    time::Duration,
};
use tokio::sync::Notify;

#[tokio::test]
async fn command_consumes_a_send_only_input() {
    use std::{cell::RefCell, sync::atomic::AtomicU32};

    async fn echo(_: Context, value: RefCell<AtomicU32>) -> Result<u32, ()> {
        tokio::task::yield_now().await;
        Ok(value.into_inner().into_inner())
    }

    let mut catalog = Catalog::new();
    catalog.command("echo", 1, echo).unwrap();
    #[cfg(feature = "schema")]
    catalog.command_with_schema("echo", 2, echo).unwrap();
    let agent = Agent::builder(catalog).build().await.unwrap();
    for cap in agent.capabilities() {
        let request = Request::run(cap.version.to_string(), "echo", cap.version, 42).unwrap();
        let done = agent.dispatch_and_wait(request).await.unwrap();
        assert_eq!(done.output, Some(json!(42)));
    }
    agent.shutdown().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn command_result_is_bound_at_admission_even_if_edged_out_of_history() {
    let mut catalog = Catalog::new();
    catalog
        .command(
            "echo",
            1,
            |_: Context, n: u32| async move { Ok::<_, ()>(n) },
        )
        .unwrap();
    let agent = Agent::builder(catalog)
        .max_commands(1)
        .build()
        .await
        .unwrap();
    assert!(agent.is_ready());
    let cmd = Request::run("job", "echo", 1, 9).unwrap();
    let mut bound = std::pin::pin!(agent.dispatch_and_wait(cmd.clone()));
    tokio::select! {biased; _=&mut bound=>panic!("controller has not run yet"),_=std::future::ready(())=>()}
    let done = agent.wait_for("job").await.unwrap();
    assert_eq!(done.output, Some(json!(9)));
    agent
        .dispatch_and_wait(Request::run("other", "echo", 1, 5).unwrap())
        .await
        .unwrap();
    assert!(matches!(
        agent.status("job").await,
        Err(AgentError::NotFound)
    ));
    assert_eq!(bound.await.unwrap(), done);
    agent.shutdown().await.unwrap();
    assert!(!agent.is_ready());
}

#[tokio::test(start_paused = true)]
async fn superseding_revision_wakes_observer_without_leaking_a_new_result() {
    let mut catalog = Catalog::new();
    catalog
        .resource("ensure", 1, |ctx: Context, n: u32| async move {
            if n == 1 {
                ctx.cancelled().await;
            }
            Ok::<_, ()>(n)
        })
        .unwrap();
    let agent = Agent::builder(catalog).build().await.unwrap();
    let mut first =
        std::pin::pin!(agent.dispatch_and_wait(Request::apply("key", "ensure", 1, 1, 1).unwrap()));
    tokio::select! {biased; _=&mut first=>panic!("still waiting"),_=std::future::ready(())=>()}
    let second = agent
        .dispatch_and_wait(Request::apply("key", "ensure", 1, 2, 2).unwrap())
        .await
        .unwrap();
    assert_eq!(second.output, Some(json!(2)));
    assert_eq!(agent.wait_for("key").await.unwrap(), second);
    assert!(matches!(first.await, Err(AgentError::Stale)));
    agent.shutdown().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn local_policy_guards_dedup_status_and_queued_execution() {
    let mut catalog = Catalog::new();
    let started = Arc::new(Notify::new());
    let gate = started.clone();
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    catalog
        .command("work", 1, move |ctx: Context, _: ()| {
            let gate = gate.clone();
            let count = count.clone();
            async move {
                count.fetch_add(1, SeqCst);
                if ctx.key().as_str() == "first" {
                    gate.notify_one();
                    ctx.cancelled().await;
                }
                Ok::<_, ()>("private")
            }
        })
        .unwrap();
    let allowed = Arc::new(AtomicBool::new(true));
    let flag = allowed.clone();
    let agent = Agent::builder(catalog)
        .max_concurrent_attempts(1)
        .authorize(move |r: &Request| match r {
            Request::Cancel { .. } => true,
            Request::Status { id } if id == "second" => true,
            _ => flag.load(SeqCst),
        })
        .build()
        .await
        .unwrap();
    let first = Request::run("first", "work", 1, ()).unwrap();
    agent.dispatch(first.clone()).await.unwrap();
    started.notified().await;
    agent
        .dispatch(Request::run("second", "work", 1, ()).unwrap())
        .await
        .unwrap();
    assert_eq!(agent.commands().await.unwrap().len(), 2);
    allowed.store(false, SeqCst);
    let visible = agent.commands().await.unwrap();
    assert_eq!(visible.len(), 1);
    assert_eq!(visible[0].id, "second");
    assert!(matches!(
        agent.dispatch(first).await,
        Err(AgentError::Unauthorized)
    ));
    assert!(matches!(
        agent.status("first").await,
        Err(AgentError::Unauthorized)
    ));
    agent
        .dispatch(Request::cancel("first").unwrap())
        .await
        .unwrap();
    let denied = agent.wait_for("second").await.unwrap();
    assert_eq!(denied.failure, Some(Failure::Unauthorized));
    assert_eq!(calls.load(SeqCst), 1);
    agent.shutdown().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn scheduled_resource_rechecks_honor_policy_revocation() {
    let mut catalog = Catalog::new();
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    catalog
        .resource("check", 1, move |_: Context, _: ()| {
            count.fetch_add(1, SeqCst);
            async { Ok::<_, ()>(()) }
        })
        .unwrap();
    let allowed = Arc::new(AtomicBool::new(true));
    let flag = allowed.clone();
    let agent = Agent::builder(catalog)
        .reconcile_interval(Duration::from_secs(1))
        .authorize(move |r: &Request| matches!(r, Request::Status { .. }) || flag.load(SeqCst))
        .build()
        .await
        .unwrap();
    let status = agent
        .dispatch_and_wait(Request::apply("r", "check", 1, 1, ()).unwrap())
        .await
        .unwrap();
    assert_eq!(status.phase, Phase::Ready);
    let (_, mut events) = agent.subscribe();
    allowed.store(false, SeqCst);
    tokio::time::advance(Duration::from_secs(1)).await;
    events.recv().await.unwrap();
    assert_eq!(
        agent.wait_for("r").await.unwrap().failure,
        Some(Failure::Unauthorized)
    );
    assert_eq!(calls.load(SeqCst), 1);
    agent.shutdown().await.unwrap();
}

#[cfg(feature = "schema")]
#[tokio::test]
async fn generated_schema_validates_before_deserializing_or_changing_revision() {
    #[derive(serde::Deserialize, schemars::JsonSchema, Clone)]
    struct Port {
        #[schemars(range(min = 1, max = 100))]
        port: u16,
    }
    async fn echo(_: Context, input: Port) -> Result<u16, ()> {
        Ok(input.port)
    }
    let mut catalog = Catalog::new();
    catalog.command_with_schema("check", 1, echo).unwrap();
    catalog.resource_with_schema("ensure", 1, echo).unwrap();
    catalog.command("unchecked", 1, echo).unwrap();
    let agent = Agent::builder(catalog).build().await.unwrap();
    for cap in &agent.capabilities()[..2] {
        assert!(cap.input_schema.as_ref().unwrap()["properties"]["port"]["minimum"].is_number());
    }
    assert!(agent.capabilities()[2].input_schema.is_none());
    let invalid = json!({"port":0});
    let cmd = Request::run("x", "check", 1, &invalid).unwrap();
    let AgentError::InvalidInput(error) = agent.dispatch(cmd).await.unwrap_err() else {
        panic!("expected input rejection");
    };
    assert!(error.detail().contains("/port"));
    let ok = Request::run("x", "unchecked", 1, &invalid).unwrap();
    assert_eq!(
        agent.dispatch_and_wait(ok).await.unwrap().output,
        Some(json!(0))
    );
    let current = agent
        .dispatch_and_wait(Request::apply("r", "ensure", 1, 1, json!({"port":9})).unwrap())
        .await
        .unwrap();
    assert!(matches!(
        agent
            .dispatch(Request::apply("r", "ensure", 1, 2, &invalid).unwrap())
            .await,
        Err(AgentError::InvalidInput(_))
    ));
    assert_eq!(agent.status("r").await.unwrap(), current);
    agent.shutdown().await.unwrap();
}

#[tokio::test]
async fn faulty_caller_cannot_bring_down_the_controller() {
    use std::task::{Context as Poll, Wake, Waker};
    struct Broken;
    impl Wake for Broken {
        fn wake(self: Arc<Self>) {
            panic!("faulty receiver");
        }
    }
    let mut catalog = Catalog::new();
    catalog
        .command("double", 1, |_: Context, n: u16| async move {
            Ok::<_, ()>(2 * u32::from(n))
        })
        .unwrap();
    let agent = Agent::builder(catalog).build().await.unwrap();
    let cmd = Request::run("one", "double", 1, 21).unwrap();
    let mut first = std::pin::pin!(agent.dispatch(cmd));
    let waker = Waker::from(Arc::new(Broken));
    assert!(
        first
            .as_mut()
            .poll(&mut Poll::from_waker(&waker))
            .is_pending()
    );
    let result = agent.wait_for("one").await.unwrap();
    assert_eq!(result.decode_output::<u32>().unwrap(), Some(42));
    agent.shutdown().await.unwrap();
}

#[tokio::test]
async fn invalid_input_keeps_sensitive_details_out_of_automatic_diagnostics() {
    let mut catalog = Catalog::new();
    catalog
        .command(
            "check",
            2,
            |_: Context, n: u32| async move { Ok::<_, ()>(n) },
        )
        .unwrap();
    let agent = Agent::builder(catalog).build().await.unwrap();
    let req = Request::run("a", "check", 2, "private-value").unwrap();
    let err = agent.dispatch(req).await.unwrap_err();
    assert_eq!(err.code(), "invalid_input");
    assert!(err.to_string().contains("check v2"));
    assert!(!format!("{err} {err:?}").contains("private-value"));
    assert!(std::error::Error::source(&err).is_none());
    let AgentError::InvalidInput(error) = err else {
        unreachable!()
    };
    assert!(error.detail().contains("private-value"));
    agent.shutdown().await.unwrap();
}

#[tokio::test]
async fn invalid_limits_identify_the_setting() {
    let new = || Agent::builder(Catalog::new());
    for (builder, name) in [
        (new().queue_capacity(0), "queue_capacity"),
        (new().payload_limit(0), "payload_limit"),
        (new().storage_timeout(Duration::ZERO), "storage_timeout"),
        (
            new().reconcile_interval(Duration::ZERO),
            "reconcile_interval",
        ),
        (new().max_commands(usize::MAX), "max_commands"),
    ] {
        let Err(error) = builder.build().await else {
            panic!("accepted {name}")
        };
        assert_eq!(error.code(), "invalid_config");
        assert!(error.to_string().contains(name));
    }
}
