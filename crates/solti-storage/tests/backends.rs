//! Exercise the public backends against isolated temporary directories.
use std::{fs, os::unix::fs::symlink};
#[cfg(feature = "sqlite")]
use std::{
    os::unix::fs::PermissionsExt,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use solti_storage::FileStore;
use tempfile::tempdir;
#[cfg(feature = "sqlite")]
use {
    serde_json::json,
    solti_agent::{Agent, Catalog, Phase, Request},
    solti_storage::{SqliteStore, Store},
};

const STAGING: &str = ".solti-state.json.tmp";

#[cfg(feature = "sqlite")]
fn request() -> Request {
    Request::Run {
        id: "task".into(),
        operation: "echo".into(),
        version: 1,
        input: json!("x".repeat(24_000)),
    }
}

#[cfg(feature = "sqlite")]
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
