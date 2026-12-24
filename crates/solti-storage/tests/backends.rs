//! Exercise the public backends against isolated temporary directories.
use std::{
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use serde_json::json;
use solti_agent::{Agent, Catalog, Phase, Request};
#[cfg(feature = "sqlite")]
use solti_storage::SqliteStore;
use solti_storage::{FileStore, Store};
use tempfile::tempdir;

const STAGING: &str = ".solti-state.json.tmp";

fn request() -> Request {
    Request::Run {
        id: "task".into(),
        operation: "echo".into(),
        version: 1,
        input: json!("x".repeat(24_000)),
    }
}

async fn restart<S: Store>(open: impl Fn(&Path) -> S, name: &str) {
    let directory = tempdir().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    for _ in 0..2 {
        let counter = calls.clone();
        let mut catalog = Catalog::new();
        catalog
            .command("echo", 1, move |_, value: String| {
                counter.fetch_add(1, Ordering::Relaxed);
                async move { Ok::<_, ()>(value) }
            })
            .unwrap();
        let agent = Agent::builder(catalog)
            .store(open(directory.path()))
            .build()
            .await
            .unwrap();
        assert!(FileStore::open(directory.path()).is_err());
        #[cfg(feature = "sqlite")]
        assert!(SqliteStore::open(directory.path()).is_err());
        let result = agent.dispatch_and_wait(request()).await.unwrap();
        assert_eq!(result.phase, Phase::Succeeded);
        assert_eq!(result.output, Some(json!("x".repeat(24_000))));
        agent.shutdown().await.unwrap();
    }
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    let path = directory.path().join(name);
    assert_eq!(
        fs::metadata(path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    #[cfg(feature = "sqlite")]
    if name == "state.json" {
        assert!(SqliteStore::open(directory.path()).is_err());
    } else {
        assert!(FileStore::open(directory.path()).is_err());
    }
}

#[tokio::test]
async fn private_json_survives_restart() {
    restart(|path| FileStore::open(path).unwrap(), "state.json").await;
}

#[tokio::test]
#[cfg(feature = "sqlite")]
async fn private_sqlite_survives_restart() {
    restart(|path| SqliteStore::open(path).unwrap(), "state.sqlite3").await;
}

#[test]
fn lock_and_staging_paths_refuse_links_and_directories() {
    for name in ["state.lock", STAGING] {
        for kind in ["hardlink", "symlink", "directory"] {
            let dir = tempdir().unwrap();
            let original = tempfile::NamedTempFile::new_in(dir.path()).unwrap();
            let path = dir.path().join(name);
            match kind {
                "hardlink" => fs::hard_link(original.path(), &path).unwrap(),
                "symlink" => symlink(original.path(), &path).unwrap(),
                _ => fs::create_dir(&path).unwrap(),
            }
            assert!(FileStore::open(dir.path()).is_err());
            assert!(path.exists());
        }
    }
}

#[tokio::test]
async fn json_recovery_removes_only_the_reserved_file_after_locking() {
    let dir = tempdir().unwrap();
    let path = dir.path();
    let agent = Agent::builder(Catalog::new())
        .store(FileStore::open(path).unwrap())
        .build()
        .await
        .unwrap();
    agent.shutdown().await.unwrap();
    let committed = fs::read(path.join("state.json")).unwrap();
    let owner = FileStore::open(path).unwrap();
    let snapshot = owner.load().await.unwrap().unwrap();
    let legacy = tempfile::NamedTempFile::new_in(path).unwrap();
    let staging = path.join(STAGING);
    fs::write(&staging, b"partial").unwrap();
    fs::set_permissions(&staging, fs::Permissions::from_mode(0o600)).unwrap();

    assert!(FileStore::open(path).is_err());
    assert!(owner.save(&snapshot).await.is_err());
    assert_eq!(fs::read(&staging).unwrap(), b"partial");
    drop(owner);

    let recovered = FileStore::open(path).unwrap();
    assert!(!staging.exists());
    assert!(legacy.path().exists());
    assert_eq!(fs::read(path.join("state.json")).unwrap(), committed);
    recovered.save(&snapshot).await.unwrap();
    assert!(!staging.exists());
}

#[tokio::test]
async fn sparse_oversized_json_is_rejected_before_reading() {
    let dir = tempdir().unwrap();
    let file = tempfile::NamedTempFile::new_in(dir.path()).unwrap();
    file.as_file().set_len(128 * 1024 * 1024 + 1).unwrap();
    file.persist(dir.path().join("state.json")).unwrap();
    let store = FileStore::open(dir.path()).unwrap();
    let error = store.load().await.unwrap_err();
    assert_eq!(
        error.downcast_ref::<std::io::Error>().unwrap().kind(),
        std::io::ErrorKind::FileTooLarge
    );
}

#[cfg(feature = "sqlite")]
#[test]
fn sqlite_refuses_unsafe_database_and_journal_paths() {
    for name in [
        "state.sqlite3",
        "state.sqlite3-journal",
        "state.sqlite3-wal",
        "state.sqlite3-shm",
    ] {
        let dir = tempdir().unwrap();
        let path = dir.path().join(name);
        symlink("missing", &path).unwrap();
        assert!(SqliteStore::open(dir.path()).is_err());
        assert!(!dir.path().join("missing").exists());
    }
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn sqlite_refuses_missing_row_and_invalid_json() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("state.sqlite3");
    let store = SqliteStore::open(dir.path()).unwrap();
    assert!(store.load().await.unwrap().is_none());
    drop(store);
    let change = |sql| {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(sql).unwrap();
    };
    change("UPDATE checkpoint SET payload=x'7b'");
    let store = SqliteStore::open(dir.path()).unwrap();
    assert!(store.load().await.is_err());
    drop(store);
    change("DELETE FROM checkpoint");
    assert!(SqliteStore::open(dir.path()).is_err());
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn sqlite_aborted_replacement_preserves_the_previous_snapshot() {
    let dir = tempdir().unwrap();
    let store = SqliteStore::open(dir.path()).unwrap();
    let agent = Agent::builder(Catalog::new())
        .store(store)
        .build()
        .await
        .unwrap();
    agent.shutdown().await.unwrap();

    let path = dir.path().join("state.sqlite3");
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute_batch(
        "CREATE TRIGGER stop_write AFTER UPDATE ON checkpoint
         BEGIN SELECT RAISE(ABORT, 'test transaction failure'); END;",
    )
    .unwrap();
    drop(conn);

    let store = SqliteStore::open(dir.path()).unwrap();
    let before = store.load().await.unwrap().unwrap();
    assert!(store.save(&before).await.is_err());
    drop(store);
    let reopened = SqliteStore::open(dir.path()).unwrap();
    let after = reopened.load().await.unwrap().unwrap();
    assert_eq!(
        serde_json::to_value(before).unwrap(),
        serde_json::to_value(after).unwrap()
    );
}

#[tokio::test]
async fn clean_shutdown_cancels_unlaunched_resource_revisions_and_preserves_desired_state() {
    use std::time::Duration;
    use tokio::sync::Notify;
    let directory = tempdir().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let catalog = || {
        let mut catalog = Catalog::new();
        let (calls, started, release) = (calls.clone(), started.clone(), release.clone());
        catalog
            .resource("ensure", 1, move |_, n: u32| {
                let (started, release) = (started.clone(), release.clone());
                calls.fetch_add(1, Ordering::SeqCst);
                async move {
                    started.notify_one();
                    release.notified().await;
                    Ok::<_, ()>(n)
                }
            })
            .unwrap();
        catalog
    };
    let open = || {
        Agent::builder(catalog())
            .store(FileStore::open(directory.path()).unwrap())
            .grace(Duration::from_secs(60))
            .build()
    };
    let apply =
        |revision: u64| Request::apply("r", "ensure", 1, revision, revision as u32).unwrap();
    let first = open().await.unwrap();
    first.dispatch(apply(1)).await.unwrap();
    started.notified().await;
    first.dispatch(apply(2)).await.unwrap();
    let mut shutdown = std::pin::pin!(first.shutdown());
    tokio::select! { biased; _ = &mut shutdown => panic!("old owner is still active"), _ = std::future::ready(()) => () }
    release.notify_one();
    shutdown.await.unwrap();
    assert!(first.snapshot().closed && first.snapshot().submissions.is_empty());
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    let check = || {
        let state: serde_json::Value =
            serde_json::from_slice(&fs::read(directory.path().join("state.json")).unwrap())
                .unwrap();
        let status = &state["records"]["r"]["status"];
        assert_eq!(status["phase"], "cancelled");
        assert_eq!(status["revision"], 2);
        assert_eq!(status["stop_requested"], true);
        assert!(status["output"].is_null());
    };
    check();

    // No first pass has run when the restored controller is shut down inline.
    let restored = open().await.unwrap();
    restored.shutdown().await.unwrap();
    assert!(restored.snapshot().closed && restored.snapshot().submissions.is_empty());
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    check();

    // The cancelled pass did not delete the desired target. A new controller
    // actually reconciles revision 2 when allowed to execute.
    let resumed = open().await.unwrap();
    started.notified().await;
    release.notify_one();
    let ready = resumed.dispatch_and_wait(apply(2)).await.unwrap();
    assert_eq!(ready.phase, Phase::Ready);
    assert_eq!(ready.output, Some(json!(2)));
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    resumed.shutdown().await.unwrap();
}
