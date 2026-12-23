//! Single-writer and restart behavior of the on-disk adapter.
#![cfg(feature = "storage")]

use serde_json::json;
use solti::{
    Agent, Catalog, Context,
    agent::{AgentError, Phase, Request},
    storage::FileStore,
};
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::time::timeout;

fn catalog(calls: Arc<AtomicUsize>) -> Catalog {
    let mut catalog = Catalog::new();
    catalog
        .command("measure", 1, move |_: Context, n: u32| {
            let calls = calls.clone();
            async move {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok::<_, ()>(n)
            }
        })
        .unwrap();
    catalog
}

fn request() -> Request {
    Request::Run {
        id: "once".into(),
        operation: "measure".into(),
        version: 1,
        input: json!(5),
    }
}

#[tokio::test]
async fn restart_deduplicates_without_another_side_effect() {
    let dir = tempfile::tempdir().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let build = || {
        Agent::builder(catalog(calls.clone()))
            .store(FileStore::open(dir.path()).unwrap())
            .build()
    };
    let first = build().await.unwrap();
    assert!(FileStore::open(dir.path()).is_err());
    first.dispatch(request()).await.unwrap();
    timeout(Duration::from_secs(4), async {
        while first
            .dispatch(Request::Status { id: "once".into() })
            .await
            .unwrap()
            .phase
            != Phase::Succeeded
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    first.shutdown().await.unwrap();
    let file = dir.path().join("state.json");
    assert_eq!(
        fs::metadata(&file).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let restarted = build().await.unwrap();
    let receipt = restarted.dispatch(request()).await.unwrap();
    assert_eq!(receipt.phase, Phase::Succeeded);
    assert_eq!(receipt.output, Some(json!(5)));
    restarted.shutdown().await.unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn interrupted_command_is_not_replayed_after_recovery() {
    let dir = tempfile::tempdir().unwrap();
    let mut cat = Catalog::new();
    cat.command("measure", 1, |_: Context, _: u32| {
        std::future::pending::<Result<(), ()>>()
    })
    .unwrap();
    let first = Agent::builder(cat)
        .store(FileStore::open(dir.path()).unwrap())
        .grace(Duration::ZERO)
        .build()
        .await
        .unwrap();
    first.dispatch(request()).await.unwrap();
    let path = dir.path().join("state.json");
    // Capture exactly the durable intent visible during an in-flight command.
    let before_crash = fs::read(&path).unwrap();
    first.shutdown().await.unwrap();
    fs::write(&path, before_crash).unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let recovered = Agent::builder(catalog(calls.clone()))
        .store(FileStore::open(dir.path()).unwrap())
        .build()
        .await
        .unwrap();
    assert_eq!(
        recovered.dispatch(request()).await.unwrap().phase,
        Phase::Interrupted
    );
    recovered.shutdown().await.unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn invalid_checkpoint_is_never_reinitialized_silently() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("state.json");
    fs::write(&file, b"{broken").unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
    let result = Agent::builder(Catalog::new())
        .store(FileStore::open(dir.path()).unwrap())
        .build()
        .await;
    assert!(matches!(result, Err(AgentError::Storage(_))));
    assert_eq!(fs::read(file).unwrap(), b"{broken");
}

#[tokio::test]
async fn exact_float_inputs_and_unit_receipts_survive_restart() {
    let dir = tempfile::tempdir().unwrap();
    let mut catalog = Catalog::new();
    catalog
        .command("fraction", 1, |_: Context, _: f64| async {
            Ok::<_, ()>(())
        })
        .unwrap();
    let build = |catalog| {
        Agent::builder(catalog)
            .store(FileStore::open(dir.path()).unwrap())
            .build()
    };
    let first = build(catalog).await.unwrap();
    let request = Request::Run {
        id: "fraction-1".into(),
        operation: "fraction".into(),
        version: 1,
        input: json!(0.9007199254740993_f64),
    };
    first.dispatch(request.clone()).await.unwrap();
    timeout(Duration::from_secs(3), async {
        while first.dispatch(request.clone()).await.unwrap().phase == Phase::Running {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    first.shutdown().await.unwrap();
    let second = build(Catalog::new()).await.unwrap();
    let saved = second.dispatch(request).await.unwrap();
    assert_eq!(saved.phase, Phase::Succeeded);
    assert_eq!(saved.output, Some(json!(null)));
    second.shutdown().await.unwrap();
}
