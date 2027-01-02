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
fn competing_writer_identifies_lock_contention() {
    let dir = tempdir().unwrap();
    let _owner = FileStore::open(dir.path()).unwrap();
    let e = FileStore::open(dir.path()).unwrap_err();
    assert_eq!(e.kind(), std::io::ErrorKind::WouldBlock);
    assert!(e.to_string().contains("already locked"));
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

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn sqlite_replaces_only_changed_records_and_detects_a_missing_row() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("state.sqlite3");
    drop(SqliteStore::open(dir.path()).unwrap());
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute_batch(
            "CREATE TABLE writes (id TEXT);
         CREATE TRIGGER additions AFTER INSERT ON records
         BEGIN INSERT INTO writes VALUES (new.id); END;
         CREATE TRIGGER updates AFTER UPDATE ON records
         BEGIN INSERT INTO writes VALUES (new.id); END;",
        )
        .unwrap();
    let mut catalog = Catalog::new();
    catalog
        .command(
            "echo",
            1,
            |_, value: String| async move { Ok::<_, ()>(value) },
        )
        .unwrap();
    let agent = Agent::builder(catalog)
        .max_commands(2)
        .store(SqliteStore::open(dir.path()).unwrap())
        .build()
        .await
        .unwrap();
    for id in ["old", "keep", "new"] {
        let result = agent
            .dispatch_and_wait(Request::Run {
                id: id.into(),
                operation: "echo".into(),
                version: 1,
                input: json!(id),
            })
            .await
            .unwrap();
        assert_eq!(result.phase, Phase::Succeeded);
    }
    agent.shutdown().await.unwrap();
    let conn = rusqlite::Connection::open(&path).unwrap();
    // Admission, completion and shutdown. Admitting and completing "new"
    // must leave "keep" untouched.
    let writes: u32 = conn
        .query_row("SELECT count(*) FROM writes WHERE id='keep'", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(writes, 3);
    assert_eq!(
        conn.execute("DELETE FROM records WHERE id='old'", [])
            .unwrap(),
        0
    );
    assert_eq!(
        conn.execute("DELETE FROM records WHERE id='keep'", [])
            .unwrap(),
        1
    );
    drop(conn);
    assert!(SqliteStore::open(dir.path()).unwrap().load().await.is_err());
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn sqlite_upgrade_rolls_back_and_retries_on_agent_startup() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("state.sqlite3");
    let snapshot = serde_json::to_vec(&json!({
        "schema": 1, "completed": [],
        "records": {"job": {
            "request": {"type": "run", "id": "job", "operation": "echo", "version": 1, "input": "x"},
            "status": {"id": "job", "phase": "running"}
        }}
    })).unwrap();
    let conn = rusqlite::Connection::open(&path).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    conn.execute_batch(
        "PRAGMA application_id = 0x534f4c54;
         PRAGMA user_version = 1;
         CREATE TABLE checkpoint (id INTEGER PRIMARY KEY CHECK (id = 1), payload BLOB) STRICT;
         CREATE TRIGGER fail_upgrade AFTER UPDATE ON checkpoint
         BEGIN SELECT RAISE(ABORT, 'migration failure'); END;",
    )
    .unwrap();
    conn.execute("INSERT INTO checkpoint VALUES (1, ?1)", [&snapshot])
        .unwrap();
    drop(conn);

    let start = || {
        Agent::builder(Catalog::new())
            .store(SqliteStore::open(dir.path()).unwrap())
            .build()
    };
    assert!(start().await.is_err());
    let conn = rusqlite::Connection::open(&path).unwrap();
    let version = |db: &rusqlite::Connection| {
        db.query_row("PRAGMA user_version", [], |r| r.get::<_, u32>(0))
            .unwrap()
    };
    assert_eq!(version(&conn), 1);
    let saved: Vec<u8> = conn
        .query_row("SELECT payload FROM checkpoint", [], |r| r.get(0))
        .unwrap();
    assert_eq!(saved, snapshot);
    conn.execute_batch("DROP TRIGGER fail_upgrade").unwrap();
    drop(conn);

    let agent = start().await.unwrap();
    assert_eq!(agent.status("job").await.unwrap().phase, Phase::Interrupted);
    agent.shutdown().await.unwrap();
    let conn = rusqlite::Connection::open(&path).unwrap();
    assert_eq!(version(&conn), 2);
    let id: String = conn
        .query_row("SELECT id FROM records", [], |r| r.get(0))
        .unwrap();
    assert_eq!(id, "job");
}
