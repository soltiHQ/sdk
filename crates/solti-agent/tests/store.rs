//! Whole-checkpoint persistence, recovery and admission boundaries.
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering::SeqCst},
};
use std::time::Duration;

use serde_json::{Value, json};
use solti_agent::{
    Agent, AgentError, Catalog, Checkpoint, Failure, Phase, Request, Status, Store, StoreError,
};
use solti_runtime::Context;
use tokio::sync::Notify;

#[derive(Clone, Default)]
struct Backend(Arc<Mutex<Option<Value>>>);

impl Backend {
    fn fork(&self) -> Self {
        Self(Arc::new(Mutex::new(self.0.lock().unwrap().clone())))
    }
}

impl Store for Backend {
    async fn load(&self) -> Result<Option<Checkpoint>, StoreError> {
        Ok(self
            .0
            .lock()
            .unwrap()
            .clone()
            .map(serde_json::from_value)
            .transpose()?)
    }

    async fn save(&self, state: &Checkpoint) -> Result<(), StoreError> {
        *self.0.lock().unwrap() = Some(serde_json::from_slice(&serde_json::to_vec(state)?)?);
        Ok(())
    }
}

fn command() -> Request {
    Request::Run {
        id: "run".into(),
        operation: "write".into(),
        version: 1,
        input: json!(null),
    }
}

fn resource() -> Request {
    Request::Apply {
        id: "state".into(),
        operation: "ensure".into(),
        version: 1,
        revision: 8,
        input: json!(7),
    }
}

fn status(id: &str) -> Request {
    Request::Status { id: id.into() }
}

#[tokio::test]
async fn durable_intent_precedes_execution_and_only_desired_state_is_replayed() {
    let db = Backend::default();
    let saved = db.clone();
    let ready = Arc::new(Notify::new());
    let gate = ready.clone();
    let mut catalog = Catalog::new();
    catalog
        .command("write", 1, move |ctx: Context, _: ()| {
            let saved = saved.clone();
            let gate = gate.clone();
            async move {
                assert!(saved.load().await.unwrap().is_some());
                gate.notify_one();
                ctx.cancelled().await;
                Ok::<_, ()>(())
            }
        })
        .unwrap();
    catalog
        .resource(
            "ensure",
            1,
            |_: Context, n: u32| async move { Ok::<_, ()>(n) },
        )
        .unwrap();
    let agent = Agent::builder(catalog)
        .store(db.clone())
        .build()
        .await
        .unwrap();
    agent.dispatch(command()).await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), ready.notified())
        .await
        .unwrap();
    agent.dispatch(resource()).await.unwrap();
    let interrupted = db.fork();
    agent.shutdown().await.unwrap();

    // Simulate restoring the last durable checkpoint before shutdown.
    let mut catalog = Catalog::new();
    let started = Arc::new(Notify::new());
    let notify = started.clone();
    catalog
        .resource("ensure", 1, move |ctx: Context, input: u32| {
            let notify = notify.clone();
            async move {
                assert_eq!(ctx.revision(), Some(8));
                assert_eq!(input, 7);
                notify.notify_one();
                Ok::<_, ()>(input)
            }
        })
        .unwrap();
    let restored = Agent::builder(catalog)
        .store(interrupted.clone())
        .build()
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), started.notified())
        .await
        .unwrap();
    // The command handler is absent. A retained ID still resolves.
    assert_eq!(
        restored.dispatch(command()).await.unwrap().phase,
        Phase::Interrupted
    );
    restored
        .dispatch(Request::Remove {
            id: "state".into(),
            revision: 9,
        })
        .await
        .unwrap();
    restored.shutdown().await.unwrap();
    let restored = Agent::builder(Catalog::new())
        .store(interrupted)
        .build()
        .await
        .unwrap();
    assert_eq!(
        restored.dispatch(status("state")).await.unwrap().phase,
        Phase::Removed
    );
    assert!(matches!(
        restored.dispatch(resource()).await,
        Err(AgentError::Stale)
    ));
    restored.shutdown().await.unwrap();

    // In contrast, the clean-shutdown snapshot preserves the command's
    // cooperative result as well as the stop signal.
    let mut catalog = Catalog::new();
    catalog
        .resource("ensure", 1, |_: Context, _: u32| async { Ok::<_, ()>(()) })
        .unwrap();
    let clean = Agent::builder(catalog).store(db).build().await.unwrap();
    let done = clean.dispatch(command()).await.unwrap();
    assert_eq!(done.phase, Phase::Succeeded);
    assert!(done.stop_requested);
    assert_eq!(done.output, Some(Value::Null));
    clean.shutdown().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn restored_resource_uses_the_current_catalog_timeout() -> Result<(), AgentError> {
    async fn ensure(ctx: Context, _: u32) -> Result<(), ()> {
        assert_eq!(ctx.revision(), Some(8));
        tokio::time::sleep(Duration::from_secs(2)).await;
        Ok(())
    }
    let db = Backend::default();
    let mut catalog = Catalog::new();
    catalog.resource("ensure", 1, ensure)?;
    let agent = Agent::builder(catalog).store(db.clone()).build().await?;
    assert_eq!(
        agent.dispatch_and_wait(resource()).await?.phase,
        Phase::Ready
    );
    agent.shutdown().await?;

    let mut catalog = Catalog::new();
    catalog
        .resource("ensure", 1, ensure)?
        .attempt_timeout(Duration::from_secs(1))?;
    let restored = Agent::builder(catalog)
        .store(db)
        .authorize(|_: &Request| true)
        .build()
        .await?;
    assert_eq!(
        restored.wait_for("state").await?.failure,
        Some(Failure::Timeout)
    );
    restored.shutdown().await
}

#[tokio::test(start_paused = true)]
async fn missing_version_isolates_only_its_saved_resource() -> Result<(), AgentError> {
    async fn start(db: &Backend, versions: &[u32]) -> Result<Agent, AgentError> {
        let mut catalog = Catalog::new();
        for &version in versions {
            catalog.resource("ensure", version, |_: Context, n: u32| async move {
                Ok::<_, ()>(n)
            })?;
        }
        Agent::builder(catalog).store(db.clone()).build().await
    }

    let db = Backend::default();
    let initial = start(&db, &[1, 2]).await?;
    initial.dispatch_and_wait(resource()).await?;
    initial
        .dispatch(Request::apply("live", "ensure", 2, 1, 42).unwrap())
        .await?;
    initial.shutdown().await?;
    let saved = db.0.lock().unwrap().as_ref().unwrap()["records"]["state"].clone();

    let agent = start(&db, &[2]).await?;
    assert_eq!(agent.wait_for("live").await?.output, Some(json!(42)));
    let error = agent.status("state").await.unwrap_err();
    assert_eq!(error.code(), "unsupported");
    assert!(matches!(
        error,
        AgentError::UnsupportedResource { id, operation, version: 1, revision: 8 }
            if id == "state" && operation == "ensure"
    ));
    tokio::time::timeout(Duration::from_secs(1), async {
        for reply in [
            agent.wait_for("state").await,
            agent.dispatch_and_wait(resource()).await,
        ] {
            assert!(matches!(reply, Err(AgentError::UnsupportedResource { .. })));
        }
    })
    .await
    .expect("an unavailable resource must not wait for an attempt");

    let apply = |revision: u64| Request::apply("state", "ensure", 2, revision, 9).unwrap();
    assert!(matches!(
        agent.dispatch(apply(7)).await,
        Err(AgentError::Stale)
    ));
    assert!(matches!(
        agent.dispatch(apply(8)).await,
        Err(AgentError::Conflict)
    ));
    agent.shutdown().await?;

    assert_eq!(
        db.0.lock().unwrap().as_ref().unwrap()["records"]["state"],
        saved
    );
    let resumed = start(&db.fork(), &[1, 2]).await?;
    let done = resumed.wait_for("state").await?;
    assert_eq!(done.revision, Some(8));
    assert_eq!(done.output, Some(json!(7)));
    resumed.shutdown().await?;

    let updated = start(&db.fork(), &[2]).await?;
    assert_eq!(
        updated.dispatch_and_wait(apply(9)).await?.output,
        Some(json!(9))
    );
    updated.shutdown().await?;

    let empty = start(&db, &[]).await?;
    let removed = empty
        .dispatch_and_wait(Request::remove("state", 9).unwrap())
        .await?;
    assert_eq!(removed.phase, Phase::Removed);
    empty.shutdown().await
}

#[tokio::test]
async fn refuse_incompatible_checkpoint_before_executing_any_handlers() {
    let db = Backend::default();
    let mut catalog = Catalog::new();
    catalog
        .resource(
            "ensure",
            1,
            |_: Context, n: u32| async move { Ok::<_, ()>(n) },
        )
        .unwrap();
    let agent = Agent::builder(catalog)
        .store(db.clone())
        .build()
        .await
        .unwrap();
    agent.dispatch(resource()).await.unwrap();
    agent.shutdown().await.unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let catalog = || {
        let count = calls.clone();
        let mut catalog = Catalog::new();
        catalog
            .resource("ensure", 1, move |_: Context, n: u32| {
                count.fetch_add(1, SeqCst);
                async move { Ok::<_, ()>(n) }
            })
            .unwrap();
        catalog
    };
    assert!(matches!(
        Agent::builder(catalog())
            .store(db.clone())
            .max_resources(0)
            .build()
            .await,
        Err(AgentError::InvalidCheckpoint)
    ));
    for bad in ["schema", "revision", "id", "size", "input", "duplicate"] {
        let damaged = db.fork();
        {
            let mut guard = damaged.0.lock().unwrap();
            let snapshot = guard.as_mut().unwrap();
            match bad {
                "schema" => snapshot["schema"] = json!(999),
                "revision" => snapshot["records"]["state"]["status"]["revision"] = json!(9),
                "id" => snapshot["records"]["state"]["request"]["id"] = json!("other"),
                "input" => snapshot["records"]["state"]["request"]["input"] = json!("not a u32"),
                "size" => {
                    snapshot["records"]["state"]["request"]["input"] = json!("x".repeat(65537))
                }
                _ => snapshot["completed"] = json!(["state", "state"]),
            }
        }
        assert!(matches!(
            Agent::builder(catalog()).store(damaged).build().await,
            Err(AgentError::InvalidCheckpoint)
        ));
    }
    assert_eq!(calls.load(SeqCst), 0);
}

struct Failing {
    saves: Arc<AtomicUsize>,
    fail_at: usize,
}

impl Store for Failing {
    async fn load(&self) -> Result<Option<Checkpoint>, StoreError> {
        Ok(None)
    }
    async fn save(&self, _: &Checkpoint) -> Result<(), StoreError> {
        if self.saves.fetch_add(1, SeqCst) == self.fail_at {
            return Err("backend unavailable".into());
        }
        Ok(())
    }
}

#[tokio::test]
async fn save_failure_closes_admission_without_executing_or_flushing_an_unconfirmed_mutation() {
    for fail_at in [0, 1] {
        let writes = Arc::new(AtomicUsize::new(0));
        let saves = Arc::new(AtomicUsize::new(0));
        let count = writes.clone();
        let mut catalog = Catalog::new();
        catalog
            .command("write", 1, move |_: Context, _: ()| {
                count.fetch_add(1, SeqCst);
                async { Ok::<_, ()>(()) }
            })
            .unwrap();
        let agent = Agent::builder(catalog)
            .store(Failing {
                saves: saves.clone(),
                fail_at,
            })
            .build()
            .await
            .unwrap();
        let reply = agent.dispatch(command()).await;
        if fail_at == 0 {
            assert!(matches!(reply, Err(AgentError::Storage(_))));
        } else {
            assert_eq!(reply.unwrap().phase, Phase::Running);
        }
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(2), agent.wait())
                .await
                .unwrap(),
            Err(AgentError::Storage(_))
        ));
        assert!(matches!(
            agent.shutdown().await,
            Err(AgentError::Storage(_))
        ));
        assert!(matches!(
            agent.dispatch(command()).await,
            Err(AgentError::Storage(_))
        ));
        assert_eq!(writes.load(SeqCst), fail_at);
        assert_eq!(saves.load(SeqCst), fail_at + 1);
    }
}

struct Paused(Arc<Notify>, Arc<Notify>);
impl Store for Paused {
    async fn load(&self) -> Result<Option<Checkpoint>, StoreError> {
        Ok(None)
    }
    async fn save(&self, _: &Checkpoint) -> Result<(), StoreError> {
        self.0.notify_one();
        self.1.notified().await;
        Ok(())
    }
}

fn assert_storage_timeout(error: AgentError) {
    let AgentError::Storage(cause) = error else {
        panic!("expected a storage timeout, got {error:?}");
    };
    assert_eq!(
        cause.downcast_ref::<std::io::Error>().unwrap().kind(),
        std::io::ErrorKind::TimedOut
    );
}

#[tokio::test(start_paused = true)]
async fn stalled_save_stops_admission_and_bounds_the_final_save() {
    for final_save in [false, true] {
        let agent = Agent::builder(Catalog::new())
            .store(Paused(Arc::new(Notify::new()), Arc::new(Notify::new())))
            .storage_timeout(Duration::from_secs(2))
            .build()
            .await
            .unwrap();
        let start = tokio::time::Instant::now();
        if !final_save {
            let remove = Request::remove("state", 1).unwrap();
            assert_storage_timeout(agent.dispatch(remove).await.unwrap_err());
        }
        assert_storage_timeout(agent.shutdown().await.unwrap_err());
        assert!(!agent.is_ready());
        assert!((2..3).contains(&start.elapsed().as_secs()));
    }
}

#[derive(Clone)]
struct SlowStore {
    delay: Duration,
    saved: Arc<Mutex<Option<Checkpoint>>>,
}

impl Store for SlowStore {
    async fn load(&self) -> Result<Option<Checkpoint>, StoreError> {
        tokio::time::sleep(self.delay).await;
        Ok(self.saved.lock().unwrap().clone())
    }

    async fn save(&self, state: &Checkpoint) -> Result<(), StoreError> {
        tokio::time::sleep(self.delay).await;
        *self.saved.lock().unwrap() = Some(state.clone());
        Ok(())
    }
}

#[tokio::test(start_paused = true)]
async fn storage_deadline_applies_to_each_load_and_save() {
    let store = SlowStore {
        delay: Duration::from_secs(31),
        saved: Arc::default(),
    };
    let start = tokio::time::Instant::now();
    let builder = Agent::builder(Catalog::new()).store(store.clone());
    assert_storage_timeout(builder.build().await.unwrap_err());
    assert!((30..31).contains(&start.elapsed().as_secs()));

    let agent = Agent::builder(Catalog::new())
        .storage_timeout(Duration::from_secs(32))
        .store(store.clone())
        .build()
        .await
        .unwrap();
    agent
        .dispatch(Request::remove("state", 1).unwrap())
        .await
        .unwrap();
    let first = store.load().await.unwrap().unwrap();
    agent
        .dispatch(Request::remove("state", 2).unwrap())
        .await
        .unwrap();
    agent.shutdown().await.unwrap();
    // A store may keep a clone across later changes to the same record.
    let revision = |state: Checkpoint| {
        serde_json::to_value(state).unwrap()["records"]["state"]["request"]["revision"].clone()
    };
    assert_eq!(revision(first), 1);
    assert_eq!(revision(store.load().await.unwrap().unwrap()), 2);
}

#[tokio::test]
async fn full_inbox_rejects_without_waiting_for_storage() {
    let started = Arc::new(Notify::new());
    let gate = Arc::new(Notify::new());
    let agent = Agent::builder(Catalog::new())
        .queue_capacity(1)
        .store(Paused(started.clone(), gate.clone()))
        .build()
        .await
        .unwrap();
    let handle = agent.clone();
    let pending = tokio::spawn(async move {
        handle
            .dispatch(Request::Remove {
                id: "state".into(),
                revision: 9,
            })
            .await
    });
    started.notified().await;
    let mut query = std::pin::pin!(agent.dispatch(status("state")));
    tokio::select! { biased; _ = &mut query => panic!("store is paused"), _ = std::future::ready(()) => () }
    assert!(matches!(
        agent.dispatch(status("other")).await,
        Err(AgentError::Busy)
    ));
    gate.notify_one();
    pending.await.unwrap().unwrap();
    assert_eq!(query.await.unwrap().phase, Phase::Removed);
    gate.notify_one();
    agent.shutdown().await.unwrap();
}

async fn roundtrip<T: serde::Serialize + Copy + Send + Sync + 'static>(
    value: T,
    limit: usize,
) -> Status {
    let db = Backend::default();
    let mut catalog = Catalog::new();
    catalog
        .command("write", 1, move |_: Context, _: ()| async move {
            Ok::<_, ()>(value)
        })
        .unwrap();
    let agent = Agent::builder(catalog)
        .store(db.clone())
        .payload_limit(limit)
        .build()
        .await
        .unwrap();
    agent.dispatch(command()).await.unwrap();
    let terminal = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let result = agent.dispatch(status("run")).await.unwrap();
            if result.phase != Phase::Running {
                break result;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    agent.shutdown().await.unwrap();
    let recovered = Agent::builder(Catalog::new())
        .store(db)
        .payload_limit(limit)
        .build()
        .await
        .unwrap();
    assert_eq!(recovered.dispatch(command()).await.unwrap(), terminal);
    recovered.shutdown().await.unwrap();
    terminal
}

#[tokio::test]
async fn exact_integer_boundaries_and_canonical_payload_limit_survive_restart() {
    let high = u128::from(u64::MAX);
    let low = i128::from(i64::MIN);
    assert_eq!(roundtrip(high, 20).await.output, Some(json!(u64::MAX)));
    assert_eq!(roundtrip(low, 20).await.output, Some(json!(i64::MIN)));
    for invalid in [
        roundtrip(high + 2, 20).await,
        roundtrip(low - 1, 64).await,
        roundtrip([high + 2], 64).await,
    ] {
        assert_eq!(invalid.phase, Phase::Failed);
        assert_eq!(invalid.failure, Some(Failure::Encoding));
        assert_eq!(invalid.output, None);
    }
    // A small f32 exponent can grow into a longer f64 decimal in Value.
    let compact = 1e13_f32;
    let bytes = serde_json::to_vec(&compact).unwrap();
    let stored = serde_json::from_slice::<Value>(&bytes).unwrap();
    assert!(serde_json::to_vec(&stored).unwrap().len() > bytes.len());
    assert_eq!(
        roundtrip(compact, bytes.len()).await.failure,
        Some(Failure::OutputLimit)
    );
}

#[tokio::test(start_paused = true)]
async fn acknowledged_cancel_survives_interruption_during_cleanup() {
    let db = Backend::default();
    let mut catalog = Catalog::new();
    let signal = Arc::new(Notify::new());
    let started = signal.clone();
    catalog
        .command("write", 1, move |ctx: Context, _: ()| {
            let signal = signal.clone();
            async move {
                signal.notify_one();
                ctx.cancelled().await;
                std::future::pending::<Result<(), ()>>().await
            }
        })
        .unwrap();
    let agent = Agent::builder(catalog)
        .store(db.clone())
        .build()
        .await
        .unwrap();
    agent.dispatch(command()).await.unwrap();
    started.notified().await;
    let receipt = agent
        .dispatch(Request::Cancel { id: "run".into() })
        .await
        .unwrap();
    assert_eq!(receipt.phase, Phase::Stopping);
    assert!(receipt.stop_requested);
    let interrupted = db.fork();
    agent.shutdown().await.unwrap();
    let recovered = Agent::builder(Catalog::new())
        .store(interrupted)
        .build()
        .await
        .unwrap();
    let done = recovered.dispatch(command()).await.unwrap();
    assert_eq!(done.phase, Phase::Interrupted);
    assert!(done.stop_requested);
    recovered.shutdown().await.unwrap();
}

#[tokio::test]
async fn shutdown_closes_admission_while_controller_awaits_store() {
    let started = Arc::new(Notify::new());
    let gate = Arc::new(Notify::new());
    let agent = Agent::builder(Catalog::new())
        .store(Paused(started.clone(), gate.clone()))
        .build()
        .await
        .unwrap();
    let handle = agent.clone();
    let admitted = tokio::spawn(async move {
        handle
            .dispatch(Request::Remove {
                id: "state".into(),
                revision: 9,
            })
            .await
    });
    started.notified().await;
    let mut queued = std::pin::pin!(agent.dispatch(status("state")));
    tokio::select! { biased; _=&mut queued => panic!("store is paused"), _=std::future::ready(())=>() }
    let mut shutdown = std::pin::pin!(agent.shutdown());
    tokio::select! { biased; _=&mut shutdown => panic!("store is paused"), _=std::future::ready(())=>() }
    assert!(matches!(
        agent.dispatch(command()).await,
        Err(AgentError::Closed)
    ));
    gate.notify_one();
    assert_eq!(admitted.await.unwrap().unwrap().phase, Phase::Removed);
    assert!(matches!(queued.await, Err(AgentError::Closed)));
    started.notified().await;
    gate.notify_one();
    shutdown.await.unwrap();
}

#[tokio::test]
async fn restored_desired_state_checks_current_host_authorization_before_recovery() {
    let db = Backend::default();
    fn catalog() -> Catalog {
        let mut catalog = Catalog::new();
        catalog
            .resource(
                "ensure",
                1,
                |_: Context, n: u32| async move { Ok::<_, ()>(n) },
            )
            .unwrap();
        catalog
    }
    let first = Agent::builder(catalog())
        .store(db.clone())
        .build()
        .await
        .unwrap();
    first.dispatch_and_wait(resource()).await.unwrap();
    first.shutdown().await.unwrap();
    let before = db.0.lock().unwrap().clone();
    for operations in [catalog(), Catalog::new()] {
        let denied = Agent::builder(operations)
            .store(db.clone())
            .authorize(|_: &Request| false)
            .build()
            .await;
        assert!(matches!(denied, Err(AgentError::Unauthorized)));
        assert_eq!(before, *db.0.lock().unwrap());
    }
}

#[tokio::test]
async fn waiters_observe_terminal_save_failure_instead_of_uncommitted_success() {
    let mut catalog = Catalog::new();
    catalog
        .command("write", 1, |_: Context, _: ()| async { Ok::<_, ()>(()) })
        .unwrap();
    let agent = Agent::builder(catalog)
        .store(Failing {
            saves: Arc::new(AtomicUsize::new(0)),
            fail_at: 1,
        })
        .build()
        .await
        .unwrap();
    assert!(matches!(
        agent.dispatch_and_wait(command()).await,
        Err(AgentError::Storage(_))
    ));
    assert!(matches!(agent.wait().await, Err(AgentError::Storage(_))));
}

struct Panicking {
    during_load: bool,
    during_creation: bool,
    saves: Arc<AtomicUsize>,
}

impl Store for Panicking {
    fn load(&self) -> impl Future<Output = Result<Option<Checkpoint>, StoreError>> + Send {
        let fault = self.during_load;
        assert!(!(fault && self.during_creation), "load creation fault");
        async move {
            assert!(!fault, "load poll fault");
            Ok(None)
        }
    }

    fn save(&self, _: &Checkpoint) -> impl Future<Output = Result<(), StoreError>> + Send {
        let fault = self.saves.fetch_add(1, SeqCst) == 1;
        assert!(!(fault && self.during_creation), "save creation fault");
        async move {
            assert!(!fault, "save poll fault");
            Ok(())
        }
    }
}

#[tokio::test]
async fn store_load_panics_are_reported_as_storage_errors() {
    for during_creation in [true, false] {
        let error = Agent::builder(Catalog::new())
            .store(Panicking {
                during_load: true,
                during_creation,
                saves: Arc::new(AtomicUsize::new(0)),
            })
            .build()
            .await
            .unwrap_err();
        let AgentError::Storage(cause) = error else {
            panic!("expected storage error: {error}")
        };
        assert_eq!(cause.to_string(), "store load panicked");
    }
}

#[tokio::test]
async fn store_save_panics_close_and_drain_without_flushing_unconfirmed_state() {
    for during_creation in [true, false] {
        let saves = Arc::new(AtomicUsize::new(0));
        let mut catalog = Catalog::new();
        let (tx, mut starts) = tokio::sync::mpsc::unbounded_channel();
        catalog
            .command("write", 1, move |ctx: Context, _: ()| {
                tx.send(ctx.clone()).unwrap();
                async move {
                    ctx.cancelled().await;
                    std::future::pending::<Result<(), ()>>().await
                }
            })
            .unwrap();
        let agent = Agent::builder(catalog)
            .grace(Duration::ZERO)
            .store(Panicking {
                during_load: false,
                during_creation,
                saves: saves.clone(),
            })
            .build()
            .await
            .unwrap();
        agent.dispatch(command()).await.unwrap();
        let active = starts.recv().await.unwrap();
        let Request::Run {
            operation,
            version,
            input,
            ..
        } = command()
        else {
            unreachable!()
        };
        let other = Request::Run {
            id: "other".into(),
            operation,
            version,
            input,
        };
        let error = agent.dispatch(other).await.unwrap_err();
        let AgentError::Storage(cause) = error else {
            panic!("expected storage error: {error}")
        };
        assert_eq!(cause.to_string(), "store save panicked");
        assert!(matches!(
            agent.shutdown().await,
            Err(AgentError::Storage(_))
        ));
        let snapshot = agent.snapshot();
        assert!(snapshot.closed && snapshot.submissions.is_empty());
        assert!(active.is_cancelled());
        assert!(matches!(
            starts.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty
                | tokio::sync::mpsc::error::TryRecvError::Disconnected)
        ));
        assert_eq!(saves.load(SeqCst), 2);
    }
}
